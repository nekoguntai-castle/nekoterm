#!/usr/bin/env bash
# Build and package NekoTerm for macOS: NekoTerm-<version>-macos-<arch>.dmg (+ .sha256).
# Mirrors scripts/windows/release.ps1.
#
# Usage:
#   scripts/macos/release.sh [--arch arm64|x64|all] [--out-dir dist] \
#     [--skip-build --bin <path>] [--skip-notices] [--allow-unchecked] [--verify-dmg]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH="arm64"
OUT_DIR="$ROOT/dist"
SKIP_BUILD=0
BIN_OVERRIDE=""
SKIP_NOTICES=0
ALLOW_UNCHECKED=0
VERIFY_DMG=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)            ARCH=$2; shift 2 ;;
    --out-dir)         OUT_DIR=$2; shift 2 ;;
    --skip-build)      SKIP_BUILD=1; shift ;;
    --bin)             BIN_OVERRIDE=$2; shift 2 ;;
    --skip-notices)    SKIP_NOTICES=1; shift ;;
    --allow-unchecked) ALLOW_UNCHECKED=1; shift ;;
    --verify-dmg)      VERIFY_DMG=1; shift ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0 ;;
    *)
      echo "release.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  arm64) ARCHES=(arm64) ;;
  x64)   ARCHES=(x64) ;;
  all)   ARCHES=(arm64 x64) ;;
  *)     echo "release.sh: --arch must be arm64, x64, or all (got '$ARCH')" >&2; exit 2 ;;
esac

if [ "$SKIP_BUILD" -eq 1 ] && [ "${#ARCHES[@]}" -gt 1 ]; then
  echo "release.sh: --skip-build cannot be combined with --arch all" >&2
  exit 2
fi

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
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]]; then
  echo "release.sh: crates/nekoterm/Cargo.toml version '$VERSION' is not X.Y.Z or X.Y.Z-rc.N" >&2
  exit 1
fi

echo "NekoTerm macOS release build: version=${VERSION} arch=${ARCH}"

if [ "$SKIP_BUILD" -eq 0 ]; then
  # gpui compiles Metal shaders at build time via `xcrun metal` in release builds.
  if ! xcrun -sdk macosx metal --version >/dev/null 2>&1; then
    echo "release.sh: Xcode Metal toolchain not found ('xcrun -sdk macosx metal' failed)." >&2
    echo "Install Xcode and run: xcodebuild -downloadComponent MetalToolchain" >&2
    exit 1
  fi
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

for a in "${ARCHES[@]}"; do
  case "$a" in
    arm64) TRIPLE="aarch64-apple-darwin" ;;
    x64)   TRIPLE="x86_64-apple-darwin" ;;
  esac

  if [ "$SKIP_BUILD" -eq 1 ]; then
    BIN="${BIN_OVERRIDE:-$TARGET_DIR/$TRIPLE/release/nekoterm}"
  else
    echo "building nekoterm --release --locked --target ${TRIPLE} ..."
    (cd "$ROOT" && cargo build --release --locked --target "$TRIPLE" -p nekoterm)
    BIN="$TARGET_DIR/$TRIPLE/release/nekoterm"
  fi

  PKG_ARGS=(
    --arch "$a"
    --bin "$BIN"
    --out-dir "$OUT_DIR"
    --version "$VERSION"
  )
  if [ "$SKIP_NOTICES" -eq 1 ]; then
    PKG_ARGS+=(--skip-notices)
  fi
  if [ "$ALLOW_UNCHECKED" -eq 1 ]; then
    PKG_ARGS+=(--allow-unchecked)
  fi
  if [ "$VERIFY_DMG" -eq 1 ]; then
    PKG_ARGS+=(--verify-dmg)
  fi

  "$ROOT/scripts/macos/package.sh" "${PKG_ARGS[@]}"
done
