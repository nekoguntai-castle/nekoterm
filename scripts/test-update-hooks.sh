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
cargo test "${PROFILE_ARGS[@]}" -p nekoterm-core --features update-test-hooks --test update_flow --test update_fixture
# `crates/nekoterm` has no unit tests gated on `update-test-hooks`; its runtime hook behavior
# is covered by `scripts/e2e-update.sh` and the `--version` control build.
