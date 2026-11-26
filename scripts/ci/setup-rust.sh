#!/usr/bin/env bash
# Install rustup (if missing) and the toolchain pinned in rust-toolchain.toml,
# then put cargo on PATH for later steps. Idempotent; a restored ~/.rustup and
# ~/.cargo cache makes this a no-op download-wise.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export PATH="$CARGO_HOME/bin:$PATH"

if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs |
    sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
fi

cd "$ROOT"
# Reads channel/components from rust-toolchain.toml.
rustup toolchain install --profile minimal --component clippy --component rustfmt "$(
  sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml
)"
rustc --version
cargo --version

if [ -n "${GITHUB_PATH:-}" ]; then
  echo "$CARGO_HOME/bin" >>"$GITHUB_PATH"
fi
