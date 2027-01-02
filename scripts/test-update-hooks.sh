#!/bin/bash
# The tests that need the update test hooks (cargo feature `update-test-hooks`): the update module against a
# local throwaway server and key (crates/nekoterm-core/tests/update_flow.rs, update_fixture.rs). They run in
# their OWN target directory with the feature on, so nothing built here is ever the binary other scripts or
# releases use. Nothing in the workspace turns the feature on by itself (see scripts/ci/check-no-test-hooks.sh).
#
#   scripts/test-update-hooks.sh
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${NEKOTERM_HOOKS_TARGET:-$ROOT/target/update-hooks}"
cd "$ROOT"
TEST_PROFILE=${NEKOTERM_TEST_PROFILE:-release}
if [ "$TEST_PROFILE" = "release" ]; then
  PROFILE_ARGS=(--release)
else
  PROFILE_ARGS=(--profile "$TEST_PROFILE")
fi
FEATURE_ARGS=(--features update-test-hooks)
if [ "${NEKOTERM_CORE_UNIFIED_FEATURES:-0}" = "1" ]; then
  # Reuse the exact nekoterm-core feature set that `nekoterm --features update-test-hooks` builds
  # so CI `build` compiles nekoterm-core once instead of twice.
  CORE_FEATS=$(bash "$ROOT/scripts/ci/core-features.sh" --with-update-hooks)
  FEATURE_ARGS=(--no-default-features --features "$CORE_FEATS")
fi
cargo test "${PROFILE_ARGS[@]}" -p nekoterm-core "${FEATURE_ARGS[@]}" --test update_flow --test update_fixture
# `crates/nekoterm` has no unit tests gated on `update-test-hooks`; its runtime hook behavior
# is covered by `scripts/e2e-update.sh` and the `--version` control build.
