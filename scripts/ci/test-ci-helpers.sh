#!/usr/bin/env bash
# Self-tests for CI optimization helper scripts:
#   - scripts/ci/prebaked-fixture-env.sh
#   - scripts/ci/check-no-doctests.sh
#   - scripts/ci/core-features.sh
#   - scripts/ci/lookup-test-bin.py
#   - scripts/ci/e2e-run.sh cleanup preservation of @sha256: pre-baked images
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

fail=0
check() {
  local name=$1 want=$2 got=$3
  if [ "$want" = "$got" ]; then
    echo "ok: $name"
  else
    echo "FAIL: $name (want '$want', got '$got')" >&2
    fail=1
  fi
}

# --- 1. prebaked-fixture-env.sh ---
out_unset=$(CI_REGISTRY="" bash "$ROOT/scripts/ci/prebaked-fixture-env.sh" --print 2>/dev/null)
check "prebaked-fixture-env: unset CI_REGISTRY emits nothing" "" "$out_unset"

env_file="$TMP/github_env"
: > "$env_file"
CI_REGISTRY="nexus.tabineko.dev" GITHUB_ENV="$env_file" \
  bash "$ROOT/scripts/ci/prebaked-fixture-env.sh" 2>/dev/null
for var in NEKOTERM_FIXTURE_IMAGE NEKOTERM_TELNET_IMAGE NEKOTERM_INBAND_IMAGE NEKOTERM_RESILIENT_IMAGE; do
  line=$(grep "^${var}=" "$env_file" || true)
  if [[ "$line" =~ ^${var}=nexus\.tabineko\.dev/nekoguntai-castle/nekoterm-[a-z-]+@sha256:[0-9a-f]{64}$ ]]; then
    echo "ok: prebaked-fixture-env: $var has valid 64-hex sha256 digest"
  else
    echo "FAIL: prebaked-fixture-env: $var invalid or missing ($line)" >&2
    fail=1
  fi
done

# Mutating a single file in a fixture context must omit ONLY that fixture's env var.
fake_root="$TMP/fake_root"
mkdir -p "$fake_root/crates/nekoterm-core/tests"
cp -R "$ROOT/crates/nekoterm-core/tests/fixture" "$fake_root/crates/nekoterm-core/tests/fixture"
echo "# drift" >> "$fake_root/crates/nekoterm-core/tests/fixture/telnet/Dockerfile"
env_file2="$TMP/github_env2"
: > "$env_file2"
PREBAKED_ROOT="$fake_root" CI_REGISTRY="nexus.tabineko.dev" GITHUB_ENV="$env_file2" \
  bash "$ROOT/scripts/ci/prebaked-fixture-env.sh" 2>/dev/null
check "prebaked-fixture-env: drifted telnet fixture omitted" "0" "$(grep -c '^NEKOTERM_TELNET_IMAGE=' "$env_file2" || true)"
check "prebaked-fixture-env: unchanged sshd fixture still emitted" "1" "$(grep -c '^NEKOTERM_FIXTURE_IMAGE=' "$env_file2" || true)"
check "prebaked-fixture-env: unchanged inband fixture still emitted" "1" "$(grep -c '^NEKOTERM_INBAND_IMAGE=' "$env_file2" || true)"
check "prebaked-fixture-env: unchanged resilient fixture still emitted" "1" "$(grep -c '^NEKOTERM_RESILIENT_IMAGE=' "$env_file2" || true)"

# --- 2. check-no-doctests.sh ---
bash "$ROOT/scripts/ci/check-no-doctests.sh" >/dev/null
check "check-no-doctests: passes on workspace" "0" "$?"

doc_ok="$TMP/doc_ok"
mkdir -p "$doc_ok/crates/demo/src"
cat > "$doc_ok/crates/demo/src/lib.rs" <<'EOF'
/// ```ignore
/// let x = 1;
/// ```
/// ```text
/// plain diagram
/// ```
pub fn f() {}
EOF
bash "$ROOT/scripts/ci/check-no-doctests.sh" "$doc_ok" >/dev/null
check "check-no-doctests: allows ignore and text fences" "0" "$?"

doc_bad="$TMP/doc_bad"
mkdir -p "$doc_bad/crates/demo/src"
cat > "$doc_bad/crates/demo/src/lib.rs" <<'EOF'
/// ```rust
/// assert_eq!(1 + 1, 2);
/// ```
pub fn f() {}
EOF
set +e
bash "$ROOT/scripts/ci/check-no-doctests.sh" "$doc_bad" >/dev/null 2>&1
rc=$?
set -e
check "check-no-doctests: fails on runnable doctest" "1" "$rc"

# --- 3. core-features.sh ---
f_base=$(bash "$ROOT/scripts/ci/core-features.sh")
f_hooks=$(bash "$ROOT/scripts/ci/core-features.sh" --with-update-hooks)
case ",$f_base," in
  *,ssh,*,resilient,*) echo "ok: core-features: includes ssh and resilient" ;;
  *) echo "FAIL: core-features missing expected features ($f_base)" >&2; fail=1 ;;
esac
case ",$f_base," in
  *,update-test-hooks,*) echo "FAIL: core-features base unexpectedly includes update-test-hooks" >&2; fail=1 ;;
  *) echo "ok: core-features: base excludes update-test-hooks" ;;
esac
case ",$f_hooks," in
  *,update-test-hooks,*) echo "ok: core-features: --with-update-hooks appends update-test-hooks" ;;
  *) echo "FAIL: core-features --with-update-hooks missing update-test-hooks ($f_hooks)" >&2; fail=1 ;;
esac

# --- 4. lookup-test-bin.py ---
fake_json="$TMP/artifacts.json"
fake_lib="$TMP/fake_lib_bin"
fake_test="$TMP/fake_test_bin"
printf '#!/bin/sh\nexit 0\n' > "$fake_lib"
printf '#!/bin/sh\nexit 0\n' > "$fake_test"
chmod +x "$fake_lib" "$fake_test"
cat > "$fake_json" <<EOF
not json
{"reason":"compiler-artifact","target":{"name":"nekoterm_core","kind":["lib"]},"profile":{"test":true},"executable":"$fake_lib"}
{"reason":"compiler-artifact","target":{"name":"telnet_docker","kind":["test"]},"profile":{"test":true},"executable":"$fake_test"}
EOF
check "lookup-test-bin: resolves lib target" "$fake_lib" "$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" lib nekoterm_core)"
check "lookup-test-bin: resolves test target" "$fake_test" "$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" test telnet_docker)"
set +e
python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" test nonexistent >/dev/null 2>&1
rc=$?
set -e
check "lookup-test-bin: fails on missing target" "1" "$rc"

# --- 5. e2e-run.sh cleanup preserves @sha256: pre-baked images ---
mkdir -p "$TMP/bin"
cat > "$TMP/bin/docker" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$DOCKER_LOG"
exit 0
EOF
chmod +x "$TMP/bin/docker"
DOCKER_LOG="$TMP/docker-cleanup.log"
: > "$DOCKER_LOG"
env -i PATH="$TMP/bin:$PATH" \
  DOCKER_LOG="$DOCKER_LOG" \
  E2E_FIXTURES=1 \
  NEKOTERM_FIXTURE_ID="test-preserve" \
  NEKOTERM_FIXTURE_IMAGE="nexus.tabineko.dev/nekoguntai-castle/nekoterm-sshd-fixture@sha256:$(printf 'a%.0s' {1..64})" \
  NEKOTERM_TELNET_IMAGE="nekoterm-telnetd-fixture:test-preserve" \
  NEKOTERM_RESILIENT_IMAGE="nexus.tabineko.dev/nekoguntai-castle/nekoterm-resilient-fixture@sha256:$(printf 'b%.0s' {1..64})" \
  bash "$ROOT/scripts/ci/e2e-run.sh" cleanup >/dev/null 2>&1
check "e2e-run cleanup: preserves digest-pinned sshd image" "0" "$(grep -c 'rmi.*nekoterm-sshd-fixture@sha256:' "$DOCKER_LOG" || true)"
check "e2e-run cleanup: preserves digest-pinned resilient image" "0" "$(grep -c 'rmi.*nekoterm-resilient-fixture@sha256:' "$DOCKER_LOG" || true)"
check "e2e-run cleanup: removes ephemeral tagged telnet image" "1" "$(grep -c 'rmi -f nekoterm-telnetd-fixture:test-preserve' "$DOCKER_LOG" || true)"

exit "$fail"
