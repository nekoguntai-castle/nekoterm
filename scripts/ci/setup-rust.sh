#!/usr/bin/env bash
# Install rustup (if missing) and the toolchain pinned in rust-toolchain.toml,
# then put cargo on PATH for later steps. Idempotent; a restored ~/.rustup and
# ~/.cargo cache makes this a no-op download-wise.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export PATH="$CARGO_HOME/bin:$PATH"

cd "$ROOT"
channel=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml | tr -d '\r')

# Check already-installed toolchains without invoking the rustup proxy inside $ROOT,
# which would silently trigger a toolchain download if rust-toolchain.toml was bumped.
have_toolchain=0
if command -v rustup >/dev/null 2>&1; then
  installed_tc=$(rustup toolchain list 2>/dev/null || true)
  if printf '%s\n' "$installed_tc" | grep -qE "^${channel}(-| |\t|$)"; then
    have_toolchain=1
  fi
elif [[ "$(rustc --version 2>/dev/null || true)" == "rustc $channel "* ]]; then
  have_toolchain=1
fi

if [ "$have_toolchain" = 1 ] \
  && [[ "$(rustc --version 2>/dev/null || true)" == "rustc $channel "* ]] \
  && cargo clippy --version >/dev/null 2>&1 \
  && cargo fmt --version >/dev/null 2>&1; then
  :
else
  if ! command -v rustup >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs |
      sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
  fi

  # Reads channel/components from rust-toolchain.toml.
  rustup toolchain install --profile minimal --component clippy --component rustfmt "$channel"
fi
rustc --version
cargo --version

if [ -n "${GITHUB_PATH:-}" ]; then
  echo "$CARGO_HOME/bin" >>"$GITHUB_PATH"
fi
