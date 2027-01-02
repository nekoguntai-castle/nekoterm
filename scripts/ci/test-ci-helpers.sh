#!/usr/bin/env bash
# Self-tests for CI optimization helper scripts:
#   - scripts/ci/prebaked-fixture-env.sh
#   - scripts/ci/check-no-doctests.sh
#   - scripts/ci/core-features.sh
#   - scripts/ci/lookup-test-bin.py
#   - scripts/ci/fetch-merge-base.sh
#   - scripts/ci/e2e-run.sh cleanup preservation of @sha256: pre-baked images & reuse-image scoping
#   - scripts/e2e-telnet.sh fixed-string wf() vs regex wfe() guard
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

# --verify-pull falls back cleanly when docker pull is unauthorized (exits 0, emits nothing).
mkdir -p "$TMP/bin-unauth" "$TMP/bin-ok"
cat > "$TMP/bin-unauth/docker" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  login) exit 1 ;;
  image) exit 1 ;;
  pull) echo "unauthorized" >&2; exit 1 ;;
  *) exit 0 ;;
esac
EOF
cat > "$TMP/bin-ok/docker" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  login) exit 0 ;;
  image) exit 1 ;;
  pull) exit 0 ;;
  *) exit 0 ;;
esac
EOF
chmod +x "$TMP/bin-unauth/docker" "$TMP/bin-ok/docker"
env_unauth="$TMP/github_env_unauth"
env_ok="$TMP/github_env_ok"
: > "$env_unauth"; : > "$env_ok"
PATH="$TMP/bin-unauth:$PATH" CI_REGISTRY="nexus.tabineko.dev" GITHUB_TOKEN="tok" GITHUB_ACTOR="bot" GITHUB_ENV="$env_unauth" \
  bash "$ROOT/scripts/ci/prebaked-fixture-env.sh" --verify-pull 2>/dev/null
check "prebaked-fixture-env --verify-pull: unauthorized pull exits 0 and emits nothing" "0" "$(wc -l < "$env_unauth" | tr -d ' ')"
PATH="$TMP/bin-ok:$PATH" CI_REGISTRY="nexus.tabineko.dev" GITHUB_TOKEN="tok" GITHUB_ACTOR="bot" GITHUB_ENV="$env_ok" \
  bash "$ROOT/scripts/ci/prebaked-fixture-env.sh" --verify-pull 2>/dev/null
check "prebaked-fixture-env --verify-pull: authorized pull emits all 4 fixtures" "4" "$(wc -l < "$env_ok" | tr -d ' ')"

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
/// ~~~sh
/// echo hi
/// ~~~
pub fn f() {}
EOF
bash "$ROOT/scripts/ci/check-no-doctests.sh" "$doc_ok" >/dev/null
check "check-no-doctests: allows ignore, text, and ~~~sh fences" "0" "$?"

expect_doctest_fail() {
  local label=$1 body=$2
  local d="$TMP/doc_bad_$(printf '%s' "$label" | tr -cs 'a-zA-Z0-9' '_')"
  mkdir -p "$d/crates/demo/src"
  printf '%s\n' "$body" > "$d/crates/demo/src/lib.rs"
  set +e
  bash "$ROOT/scripts/ci/check-no-doctests.sh" "$d" >/dev/null 2>&1
  local rc=$?
  set -e
  check "check-no-doctests: rejects $label" "1" "$rc"
}

expect_doctest_fail "backtick rust fence" '/// ```rust
/// assert_eq!(1 + 1, 2);
/// ```
pub fn f() {}'

expect_doctest_fail "tilde rust fence" '/// ~~~
/// assert_eq!(1 + 1, 2);
/// ~~~
pub fn f() {}'

expect_doctest_fail "block doc comment fence" '/**
 * ```rust
 * assert_eq!(1 + 1, 2);
 * ```
 */
pub fn f() {}'

expect_doctest_fail "4-space indented code block" '/// Example:
///
///     let x = 1;
pub fn f() {}'

expect_doctest_fail "runnable fence after unclosed fence in earlier item" '/// ```text
/// unclosed
pub fn first() {}

/// ```rust
/// assert_eq!(2, 2);
/// ```
pub fn second() {}'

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
fake_nonexec="$TMP/fake_nonexec_bin"
printf '#!/bin/sh\nexit 0\n' > "$fake_lib"
printf '#!/bin/sh\nexit 0\n' > "$fake_test"
printf 'not exec\n' > "$fake_nonexec"
chmod +x "$fake_lib" "$fake_test"
cat > "$fake_json" <<EOF
not json
{"reason":"compiler-message","message":{"rendered":"error[E0001]: sample diag\n"}}
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/nekoterm-core#0.2.3","target":{"name":"nekoterm_core","kind":["lib"]},"profile":{"test":true},"executable":"$fake_lib"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/nekoterm-core#0.2.3","target":{"name":"telnet_docker","kind":["test"]},"profile":{"test":true},"executable":"$fake_test"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/nekoterm-core#0.2.3","target":{"name":"nonexec","kind":["test"]},"profile":{"test":true},"executable":"$fake_nonexec"}
EOF
check "lookup-test-bin: resolves lib target" "$fake_lib" "$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" lib nekoterm_core)"
check "lookup-test-bin: resolves test target with --package" "$fake_test" "$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" test telnet_docker --package nekoterm-core)"
set +e
python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" test nonexistent >/dev/null 2>&1; rc_miss=$?
python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$fake_json" test nonexec >/dev/null 2>&1; rc_noexec=$?
set -e
check "lookup-test-bin: fails on missing target" "1" "$rc_miss"
check "lookup-test-bin: fails on non-executable binary" "1" "$rc_noexec"
err_out=$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" --render-errors "$fake_json" 2>&1)
check "lookup-test-bin: --render-errors prints diagnostics" "error[E0001]: sample diag" "$err_out"

# --- 5. fetch-merge-base.sh on shallow clone + detached PR ref ---
bare="$TMP/remote.git"
seed="$TMP/seed"
shallow="$TMP/shallow"
git init -q --bare "$bare"
git clone -q "$bare" "$seed"
(
  cd "$seed"
  git config user.name test
  git config user.email test@example.com
  git checkout -q -b main
  echo base > a.txt && git add a.txt && git commit -q -m "base"
  base_sha=$(git rev-parse HEAD)
  echo m2 > b.txt && git add b.txt && git commit -q -m "main-2"
  git push -q origin main
  git checkout -q -b feat "$base_sha"
  echo f1 > c.txt && git add c.txt && git commit -q -m "feat-1"
  echo f2 > d.txt && git add d.txt && git commit -q -m "feat-2"
  git push -q origin HEAD:refs/pull/1/head
  git symbolic-ref HEAD refs/heads/main
)
git --git-dir="$bare" symbolic-ref HEAD refs/heads/main
mkdir -p "$shallow"
(
  cd "$shallow"
  git init -q
  git remote add origin "$bare"
  git fetch -q --depth=1 origin refs/pull/1/head
  git checkout -q FETCH_HEAD
  base_sha=$(git --git-dir="$bare" rev-parse main~1)
  main_sha=$(git --git-dir="$bare" rev-parse main)
  bash "$ROOT/scripts/ci/fetch-merge-base.sh" "$main_sha"
  mb=$(git merge-base "$main_sha" HEAD)
  [ "$mb" = "$base_sha" ]
)
check "fetch-merge-base: resolves merge-base on shallow detached PR ref" "0" "$?"

# --- 6. e2e-run.sh cleanup preserves @sha256: pre-baked images & does not leak REUSE_IMAGE ---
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

# --- 7. e2e-telnet.sh never passes regex alternation '|' to fixed-string wf() ---
bad_wf=$(grep -nE '^[[:space:]]*wf[[:space:]].*\|' "$ROOT/scripts/e2e-telnet.sh" | grep -v '||' || true)
check "e2e-telnet.sh: fixed-string wf() never receives regex alternation" "" "$bad_wf"

exit "$fail"
