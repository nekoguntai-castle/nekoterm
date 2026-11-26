#!/usr/bin/env bash
# Install cargo-xwin (pinned) for scripts/ci/cross-windows.sh. Needs the Rust
# toolchain on PATH (scripts/ci/setup-rust.sh) and the LLVM tools
# (scripts/ci/apt-deps.sh cross). A restored ~/.cargo/bin skips the build.
set -euo pipefail

XWIN_VERSION=0.24.1
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export PATH="$CARGO_HOME/bin:$PATH"

if cargo xwin --version 2>/dev/null | grep -q "$XWIN_VERSION"; then
  echo "cargo-xwin $XWIN_VERSION already installed"
else
  cargo install cargo-xwin --locked --version "$XWIN_VERSION"
fi
cargo xwin --version
