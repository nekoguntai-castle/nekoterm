#!/bin/bash
# A normal build must never contain the update test hooks (a local server, an extra trusted key, plain
# http to loopback). The hooks are a cargo feature (`update-test-hooks`) that nothing in the workspace turns
# on by itself; this check builds the workspace the documented way, tests and benches included
# (`cargo build --workspace --all-targets` is what a person or an IDE runs, and used to switch the feature
# on through a dev-dependency), and fails if the resulting `nekoterm` says it has the hooks.
#
#   scripts/ci/check-no-test-hooks.sh [--release|--debug|--profile <name>]
#
# Checks, in this order:
#   1. `nekoterm --version` of the all-targets build does not contain "test hooks";
#   2. as a control that the check can fail: a build WITH the feature, in its own target directory, does
#      (skip with NEKOTERM_SKIP_HOOKS_CONTROL=1).
set -eu
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
cd "$ROOT"

usage() {
  echo "usage: $0 [--release|--debug|--profile <name>]" >&2
}

map_profile() {
  local p=$1
  case "$p" in
    dev|test)
      PROFILE_ARGS=(--profile "$p")
      DIR=debug
      ;;
    release)
      PROFILE_ARGS=(--release)
      DIR=release
      ;;
    *)
      PROFILE_ARGS=(--profile "$p")
      DIR=$p
      ;;
  esac
}

PROFILE_ARGS=(--release)
DIR=release
case "${1:-}" in
  "")
    [ "$#" -eq 0 ] || { usage; exit 2; }
    if [ -n "${NEKOTERM_TEST_PROFILE:-}" ]; then
      map_profile "$NEKOTERM_TEST_PROFILE"
    fi
    ;;
  --release)
    [ "$#" -eq 1 ] || { usage; exit 2; }
    PROFILE_ARGS=(--release)
    DIR=release
    ;;
  --debug)
    [ "$#" -eq 1 ] || { usage; exit 2; }
    PROFILE_ARGS=()
    DIR=debug
    ;;
  --profile)
    [ "$#" -eq 2 ] && [ -n "${2:-}" ] || { usage; exit 2; }
    map_profile "$2"
    ;;
  *)
    usage
    exit 2
    ;;
esac

cargo build "${PROFILE_ARGS[@]+"${PROFILE_ARGS[@]}"}" --workspace --all-targets
EXE=""; case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) EXE=".exe" ;; esac
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/$DIR/nekoterm$EXE"
[ -x "$BIN" ] || { echo "FAIL: $BIN was not built"; exit 1; }
V=$("$BIN" --version 2>&1) || { echo "FAIL: $BIN --version failed: $V"; exit 1; }
echo "all-targets build: $V"
case "$V" in
  *"test hooks"*) echo "FAIL: the workspace build has the update test hooks ON"; exit 1 ;;
esac

if [ "${NEKOTERM_SKIP_HOOKS_CONTROL:-0}" != 1 ]; then
  HT="${NEKOTERM_HOOKS_TARGET:-$ROOT/target/update-hooks}"
  CARGO_TARGET_DIR="$HT" cargo build "${PROFILE_ARGS[@]+"${PROFILE_ARGS[@]}"}" -p nekoterm --features update-test-hooks
  C=$("$HT/$DIR/nekoterm$EXE" --version 2>&1)
  echo "feature build:    $C"
  case "$C" in
    *"test hooks"*) ;;
    *) echo "FAIL: the control build does not say 'test hooks': this check could not fail"; exit 1 ;;
  esac
fi
echo "OK: no test hooks in a normal build"
