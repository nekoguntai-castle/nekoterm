#!/usr/bin/env bash
# Package a built Linux nekoterm binary into a portable/self-updatable tarball:
#   NekoTerm-<version>-linux-<arch>.tar.gz (+ .sha256)
#
# Containing:
#   nekoterm-<version>-linux-<arch>/
#     nekoterm
#     install-manifest.txt
#     README.txt
#     assets/nekoterm-url-handler.desktop
#     assets/shell-integration/*
#     licenses/NekoTerm-LICENSE.txt
#     licenses/THIRD-PARTY-RUST.txt
#
# Usage:
#   scripts/linux/package.sh --arch <x64|arm64> --bin <path> --out-dir <dir> \
#     [--version <ver>] [--notices <file>] [--skip-notices] \
#     [--allow-unchecked] [--verify-tar]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=""
BIN=""
OUT_DIR=""
VERSION=""
NOTICES=""
SKIP_NOTICES=0
ALLOW_UNCHECKED=0
VERIFY_TAR=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch|--bin|--out-dir|--version|--notices)
      [ "$#" -ge 2 ] || { echo "package.sh: $1 requires a value" >&2; exit 2; }
      case "$1" in
        --arch)    ARCH=$2 ;;
        --bin)     BIN=$2 ;;
        --out-dir) OUT_DIR=$2 ;;
        --version) VERSION=$2 ;;
        --notices) NOTICES=$2 ;;
      esac
      shift 2 ;;
    --skip-notices)    SKIP_NOTICES=1; shift ;;
    --allow-unchecked) ALLOW_UNCHECKED=1; shift ;;
    --verify-tar)      VERIFY_TAR=1; shift ;;
    -h|--help)
      sed -n '2,20p' "$0"
      exit 0 ;;
    *)
      echo "package.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
done

[ -n "$ARCH" ] || { echo "package.sh: --arch is required (x64 or arm64)" >&2; exit 2; }
[ -n "$BIN" ] || { echo "package.sh: --bin is required" >&2; exit 2; }
[ -n "$OUT_DIR" ] || { echo "package.sh: --out-dir is required" >&2; exit 2; }
[ -f "$BIN" ] || { echo "package.sh: binary not found: $BIN" >&2; exit 1; }

case "$ARCH" in
  x64)   TRIPLE="x86_64-unknown-linux-gnu" ;;
  arm64) TRIPLE="aarch64-unknown-linux-gnu" ;;
  *)     echo "package.sh: --arch must be x64 or arm64 (got '$ARCH')" >&2; exit 2 ;;
esac

if [ -z "$VERSION" ]; then
  VERSION=$(awk '
    /^\[package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$ROOT/crates/nekoterm/Cargo.toml")
fi
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]]; then
  echo "package.sh: version '$VERSION' is not X.Y.Z or X.Y.Z-rc.N" >&2
  exit 1
fi

# 1. Verify binary architecture, no update test hooks, and exact version string.
CHECK_ARGS=(--bin "$BIN" --arch "$ARCH" --version "$VERSION")
if [ "$ALLOW_UNCHECKED" -eq 1 ]; then
  CHECK_ARGS+=(--allow-unchecked)
fi
"$ROOT/scripts/linux/check-bin-version.sh" "${CHECK_ARGS[@]}"
BIN_SHA=$(sha256sum "$BIN" | awk '{print $1}')

WORK=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-linux-pkg.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

PKG_DIR="nekoterm-${VERSION}-linux-${ARCH}"
STAGE="$WORK/$PKG_DIR"
mkdir -p "$STAGE/assets" "$STAGE/licenses"

# 2. Copy binary and re-check SHA-256 against verified bytes.
cp "$BIN" "$STAGE/nekoterm"
chmod 755 "$STAGE/nekoterm"
COPIED_SHA=$(sha256sum "$STAGE/nekoterm" | awk '{print $1}')
if [ "$COPIED_SHA" != "$BIN_SHA" ]; then
  echo "package.sh: binary hash changed while copying into $PKG_DIR" >&2
  exit 1
fi

# 3. README and desktop / shell integration assets.
cp "$ROOT/packaging/linux/README.txt" "$STAGE/README.txt"
chmod 644 "$STAGE/README.txt"
cp "$ROOT/assets/nekoterm-url-handler.desktop" "$STAGE/assets/nekoterm-url-handler.desktop"
chmod 644 "$STAGE/assets/nekoterm-url-handler.desktop"
if [ -d "$ROOT/assets/shell-integration" ]; then
  cp -R "$ROOT/assets/shell-integration" "$STAGE/assets/shell-integration"
  chmod 755 "$STAGE/assets/shell-integration"
  find "$STAGE/assets/shell-integration" -type f -exec chmod 644 {} +
fi

# 4. Licences (NekoTerm LICENSE + Linux third-party Rust notices).
cp "$ROOT/LICENSE" "$STAGE/licenses/NekoTerm-LICENSE.txt"
chmod 644 "$STAGE/licenses/NekoTerm-LICENSE.txt"
if [ "$SKIP_NOTICES" -eq 0 ]; then
  if [ -n "$NOTICES" ]; then
    [ -f "$NOTICES" ] || { echo "package.sh: --notices not found: $NOTICES" >&2; exit 1; }
    cp "$NOTICES" "$STAGE/licenses/THIRD-PARTY-RUST.txt"
  else
    python3 "$ROOT/scripts/gen-third-party.py" --platform linux \
      --target "$TRIPLE" \
      --output "$STAGE/licenses/THIRD-PARTY-RUST.txt"
  fi
  chmod 644 "$STAGE/licenses/THIRD-PARTY-RUST.txt"
fi

# 5. Write install-manifest.txt (header matches core update manifest check).
{
  printf 'NekoTerm-linux-install-manifest 1\n'
  printf 'version=%s\n' "$VERSION"
  printf 'arch=%s\n' "$ARCH"
  (cd "$STAGE" && find . -type f | sed 's|^\./||' | LC_ALL=C sort)
} >"$STAGE/install-manifest.txt"
chmod 644 "$STAGE/install-manifest.txt"

# 6. Build deterministic POSIX ustar .tar.gz archive.
mkdir -p "$OUT_DIR"
TAR_NAME="NekoTerm-${VERSION}-linux-${ARCH}.tar.gz"
TAR_PATH="$(cd "$OUT_DIR" && pwd)/${TAR_NAME}"
TMP_TAR="$WORK/${TAR_NAME}"

tar --format=ustar --numeric-owner --owner=0 --group=0 -C "$WORK" -cf - "$PKG_DIR" \
  | gzip -n -9 >"$TMP_TAR"
mv -f "$TMP_TAR" "$TAR_PATH"

TAR_SHA=$(sha256sum "$TAR_PATH" | awk '{print $1}')
printf '%s  %s\n' "$TAR_SHA" "$TAR_NAME" >"${TAR_PATH}.sha256"

# 7. Optional extract-and-inspect verification.
if [ "$VERIFY_TAR" -eq 1 ]; then
  VERIFY_DIR="$WORK/verify"
  mkdir -p "$VERIFY_DIR"
  tar -xzf "$TAR_PATH" -C "$VERIFY_DIR"
  TOP="$VERIFY_DIR/$PKG_DIR"
  [ -d "$TOP" ] || { echo "package.sh: verify failed: $PKG_DIR missing in tarball" >&2; exit 1; }
  [ -x "$TOP/nekoterm" ] || { echo "package.sh: verify failed: executable missing in tarball" >&2; exit 1; }
  CHECK_VERIFY_ARGS=(--bin "$TOP/nekoterm" --arch "$ARCH" --version "$VERSION")
  if [ "$ALLOW_UNCHECKED" -eq 1 ]; then
    CHECK_VERIFY_ARGS+=(--allow-unchecked)
  fi
  "$ROOT/scripts/linux/check-bin-version.sh" "${CHECK_VERIFY_ARGS[@]}" >/dev/null
  [ -f "$TOP/install-manifest.txt" ] || { echo "package.sh: verify failed: install-manifest.txt missing" >&2; exit 1; }
  HDR=$(head -n 1 "$TOP/install-manifest.txt")
  [ "$HDR" = "NekoTerm-linux-install-manifest 1" ] || { echo "package.sh: verify failed: bad manifest header '$HDR'" >&2; exit 1; }
  [ -f "$TOP/README.txt" ] || { echo "package.sh: verify failed: README.txt missing" >&2; exit 1; }
  [ -f "$TOP/assets/nekoterm-url-handler.desktop" ] || { echo "package.sh: verify failed: .desktop missing" >&2; exit 1; }
  [ -f "$TOP/assets/shell-integration/nekoterm.bash" ] || { echo "package.sh: verify failed: shell integration missing" >&2; exit 1; }
  [ -f "$TOP/licenses/NekoTerm-LICENSE.txt" ] || { echo "package.sh: verify failed: LICENSE missing" >&2; exit 1; }
  if [ "$SKIP_NOTICES" -eq 0 ]; then
    [ -s "$TOP/licenses/THIRD-PARTY-RUST.txt" ] || { echo "package.sh: verify failed: THIRD-PARTY-RUST.txt missing" >&2; exit 1; }
  fi
  echo "  verified tarball contents: ${TAR_NAME}"
fi

TAR_SIZE=$(wc -c <"$TAR_PATH" | tr -d ' ')
echo "wrote ${TAR_PATH} (${TAR_SIZE} bytes, sha256 ${TAR_SHA})"
