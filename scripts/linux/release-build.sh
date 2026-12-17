#!/usr/bin/env bash
# Build and package one Linux release tarball, NekoTerm-<version>-linux-<arch>.tar.gz, with a SHA-256
# manifest next to it. Used in both places a Linux release file is built:
#   - x64: the Forgejo job in .forgejo/workflows/release.yml, on the runner's Ubuntu 22.04 image;
#   - arm64: the release machine, in an ubuntu:22.04 container (scripts/windows/add-linux-release-assets.ps1
#     starts it with Docker).
# It signs and publishes nothing: the release machine signs both files with the release key.
#
# Steps: install the build packages (scripts/ci/apt-deps.sh build, plus python3 for the notices), install
# the toolchain pinned in rust-toolchain.toml, build `nekoterm` with the release profile of Cargo.toml
# (fat LTO, as shipped), refuse a binary that needs a newer glibc than --max-glibc, package it
# (scripts/linux/package.sh --verify-tar: architecture, version, no test hooks, contents) and write
# <out-dir>/SHA256SUMS-linux-<arch>.txt (one line: "<sha256>  <file>").
#
# The glibc check is what decides which systems can run the file: the binary needs no glibc newer
# than --max-glibc (default 2.35, Ubuntu 22.04 and Debian 12 or newer). Building on Ubuntu 22.04
# meets it; a newer build image fails here instead of shipping a file older systems cannot start.
#
# Usage (run as root, or as a user with sudo, on Debian or Ubuntu, from anywhere):
#   scripts/linux/release-build.sh --arch <x64|arm64> --out-dir <dir> [--version <ver>]
#     [--commit <40-hex>] [--max-glibc 2.35] [--skip-deps]
# --version defaults to crates/nekoterm/Cargo.toml's; --commit is the commit the problem report shows
# (NEKOTERM_GIT_COMMIT; defaults to `git rev-parse HEAD` when the tree is a checkout).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=""
OUT_DIR=""
VERSION=""
COMMIT=""
MAX_GLIBC="2.35"
SKIP_DEPS=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch|--out-dir|--version|--commit|--max-glibc)
      [ "$#" -ge 2 ] || { echo "release-build.sh: $1 requires a value" >&2; exit 2; }
      case "$1" in
        --arch)      ARCH=$2 ;;
        --out-dir)   OUT_DIR=$2 ;;
        --version)   VERSION=$2 ;;
        --commit)    COMMIT=$2 ;;
        --max-glibc) MAX_GLIBC=$2 ;;
      esac
      shift 2 ;;
    --skip-deps) SKIP_DEPS=1; shift ;;
    -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
    *) echo "release-build.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  x64)   TRIPLE="x86_64-unknown-linux-gnu"; MACHINE="x86_64" ;;
  arm64) TRIPLE="aarch64-unknown-linux-gnu"; MACHINE="aarch64" ;;
  *) echo "release-build.sh: --arch must be x64 or arm64 (got '$ARCH')" >&2; exit 2 ;;
esac
[ -n "$OUT_DIR" ] || { echo "release-build.sh: --out-dir is required" >&2; exit 2; }
[[ "$MAX_GLIBC" =~ ^[0-9]+\.[0-9]+$ ]] || { echo "release-build.sh: --max-glibc must look like 2.35" >&2; exit 2; }
# Native builds only: package.sh runs the binary to check its version, and a cross-built file
# would need --allow-unchecked, which a release never uses.
if [ "$(uname -m)" != "$MACHINE" ]; then
  echo "release-build.sh: this machine is $(uname -m); a $ARCH release file is built on $MACHINE" >&2
  exit 1
fi

cd "$ROOT"
crate_version=$(awk '
  /^\[package\]/ { in_pkg = 1; next }
  /^\[/ { in_pkg = 0 }
  in_pkg && /^version[[:space:]]*=/ { sub(/^[^"]*"/, ""); sub(/".*$/, ""); print; exit }
' crates/nekoterm/Cargo.toml | tr -d '\r')
[ -n "$VERSION" ] || VERSION=$crate_version
if [ "$VERSION" != "$crate_version" ]; then
  echo "release-build.sh: --version $VERSION but crates/nekoterm/Cargo.toml says $crate_version" >&2
  exit 1
fi
if [ -z "$COMMIT" ] && git -C "$ROOT" rev-parse --verify -q HEAD >/dev/null 2>&1; then
  COMMIT=$(git -C "$ROOT" rev-parse HEAD)
fi
[[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || { echo "release-build.sh: --commit must be a 40-digit commit hash (got '$COMMIT')" >&2; exit 2; }

echo "== NekoTerm $VERSION, linux-$ARCH, commit $COMMIT =="
# In a subshell: /etc/os-release sets VERSION, which would replace the release version.
if [ -r /etc/os-release ]; then (. /etc/os-release; echo "build system: ${PRETTY_NAME:-unknown}"); fi
ldd --version 2>&1 | sed -n 1p   # sed reads it all: head would end the pipe early (SIGPIPE under pipefail)

if [ "$SKIP_DEPS" -eq 0 ]; then
  echo "== build packages =="
  bash scripts/ci/apt-deps.sh build
  SUDO=""
  [ "$(id -u)" = 0 ] || SUDO="sudo"
  DEBIAN_FRONTEND=noninteractive $SUDO apt-get install -y -qq --no-install-recommends \
    ca-certificates curl python3 binutils git
fi

echo "== Rust toolchain =="
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export PATH="$CARGO_HOME/bin:$PATH"
channel=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' rust-toolchain.toml | head -n 1 | tr -d '\r')
[ -n "$channel" ] || { echo "release-build.sh: no channel in rust-toolchain.toml" >&2; exit 1; }
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs |
    sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
fi
rustup toolchain install "$channel" --profile minimal --no-self-update
v=$(rustc "+$channel" --version)
echo "$v"
case "$v" in
  "rustc $channel "*) ;;
  *) echo "release-build.sh: rustc reports '$v', rust-toolchain.toml pins $channel" >&2; exit 1 ;;
esac

echo "== build =="
# 12 digits, as the Windows release and a build in a checkout show it (build.rs: git rev-parse --short=12).
export NEKOTERM_GIT_COMMIT="${COMMIT:0:12}"
export RUSTFLAGS="-C link-arg=-fuse-ld=lld"
cargo fetch --locked --target "$TRIPLE"
cargo build --release --locked --target "$TRIPLE" -p nekoterm
BIN="${CARGO_TARGET_DIR:-target}/$TRIPLE/release/nekoterm"

echo "== glibc floor =="
# Highest GLIBC_x.y symbol version the binary needs.
need=$(objdump -T "$BIN" | { grep -o 'GLIBC_[0-9][0-9.]*' || true; } | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
[ -n "$need" ] || { echo "release-build.sh: no GLIBC symbol versions found in $BIN" >&2; exit 1; }
newest=$(printf '%s\n%s\n' "$need" "$MAX_GLIBC" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
if [ "$newest" != "$MAX_GLIBC" ]; then
  echo "release-build.sh: the binary needs glibc $need, newer than the floor $MAX_GLIBC (build on an older system)" >&2
  exit 1
fi
echo "needs glibc $need (floor $MAX_GLIBC)"

echo "== package =="
mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)
NAME="NekoTerm-${VERSION}-linux-${ARCH}.tar.gz"
rm -f "$OUT_DIR/$NAME" "$OUT_DIR/$NAME.sha256" "$OUT_DIR/SHA256SUMS-linux-$ARCH.txt"
scripts/linux/package.sh --arch "$ARCH" --bin "$BIN" --out-dir "$OUT_DIR" --version "$VERSION" --verify-tar
# package.sh also writes a .sha256 sidecar; the release does not publish it (minisign covers the file).
rm -f "$OUT_DIR/$NAME.sha256"
(cd "$OUT_DIR" && sha256sum -- "$NAME") >"$OUT_DIR/SHA256SUMS-linux-$ARCH.txt"
cat "$OUT_DIR/SHA256SUMS-linux-$ARCH.txt"
