#!/usr/bin/env bash
# Unit tests for scripts/ci/run-test-bins-parallel.sh.
# Self-contained: uses synthetic JSON lines and dummy shell executables in mktemp -d (no Cargo needed).
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
RUNNER=$ROOT/scripts/ci/run-test-bins-parallel.sh
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fail=0

check_eq() {
  local label=$1 expected=$2 actual=$3
  if [ "$expected" = "$actual" ]; then
    echo "ok: $label"
  else
    echo "FAIL: $label: expected [$expected], got [$actual]"
    fail=1
  fi
}

check_contains() {
  local label=$1 needle=$2 haystack=$3
  if printf '%s\n' "$haystack" | grep -qF -- "$needle"; then
    echo "ok: $label"
  else
    echo "FAIL: $label: output missing [$needle]"
    printf '%s\n' "$haystack"
    fail=1
  fi
}

json_escape() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

# 1. Invalid TEST_JOBS exits 2.
printf '' > "$TMP/empty.json"
for bad in 0 -1 abc; do
  TEST_JOBS="$bad" bash "$RUNNER" "$TMP/empty.json" >/dev/null 2>&1
  check_eq "invalid TEST_JOBS='$bad' exits 2" "2" "$?"
done

# 2. Empty JSON / 0 test executables exits non-zero.
out=$(bash "$RUNNER" "$TMP/empty.json" 2>&1)
rc=$?
[ "$rc" -ne 0 ] && [ "$rc" -ne 2 ]
check_eq "empty JSON exits non-zero (non-usage)" "0" "$?"
check_contains "empty JSON reports missing executables" "no test executables" "$out"

printf 'not json\n{"reason":"compiler-artifact","profile":{"test":false},"executable":"/bin/true"}\n{"reason":"build-finished","success":true}\n' > "$TMP/nontest.json"
out=$(bash "$RUNNER" "$TMP/nontest.json" 2>&1)
rc=$?
[ "$rc" -ne 0 ]
check_eq "0 test executables exits non-zero" "0" "$?"

# 3. Multiple passing binaries run in parallel, receive exact per-binary CARGO_MANIFEST_DIR and cwd, and exit 0.
mkdir -p "$TMP/pkg_a" "$TMP/pkg_b" "$TMP/bin"
cat > "$TMP/bin/test_a" <<'EOF'
#!/usr/bin/env bash
set -eu
touch "$1/started_a"
i=0
while [ ! -f "$1/started_b" ] && [ "$i" -lt 40 ]; do
  sleep 0.05
  i=$((i + 1))
done
if [ ! -f "$1/started_b" ]; then
  echo "ERROR: peer started_b did not appear (not running concurrently)" >&2
  exit 1
fi
echo "a cwd=$(pwd -P) manifest=$CARGO_MANIFEST_DIR pkg=${CARGO_PKG_NAME:-}"
EOF
cat > "$TMP/bin/test_b" <<'EOF'
#!/usr/bin/env bash
set -eu
touch "$1/started_b"
i=0
while [ ! -f "$1/started_a" ] && [ "$i" -lt 40 ]; do
  sleep 0.05
  i=$((i + 1))
done
if [ ! -f "$1/started_a" ]; then
  echo "ERROR: peer started_a did not appear (not running concurrently)" >&2
  exit 1
fi
echo "b cwd=$(pwd -P) manifest=$CARGO_MANIFEST_DIR pkg=${CARGO_PKG_NAME:-}"
EOF
chmod +x "$TMP/bin/test_a" "$TMP/bin/test_b"

# Wrapper scripts that pass $TMP/sync to test_a / test_b (Cargo test executables take no positional sync dir).
mkdir -p "$TMP/sync"
cat > "$TMP/bin/run_a.sh" <<EOF
#!/usr/bin/env bash
exec "$TMP/bin/test_a" "$TMP/sync"
EOF
cat > "$TMP/bin/run_b.sh" <<EOF
#!/usr/bin/env bash
exec "$TMP/bin/test_b" "$TMP/sync"
EOF
chmod +x "$TMP/bin/run_a.sh" "$TMP/bin/run_b.sh"

pkg_a_phys=$(cd "$TMP/pkg_a" && pwd -P)
pkg_b_phys=$(cd "$TMP/pkg_b" && pwd -P)

cat > "$TMP/pass.json" <<EOF
{"reason":"compiler-artifact","package_id":"path+file:///repo/pkg_a#0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"test_a"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/run_a.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/pkg_b#pkg-b@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_b/Cargo.toml")","target":{"name":"test_b"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/run_b.sh")"}
EOF

out=$(TEST_JOBS=2 bash "$RUNNER" "$TMP/pass.json" 2>&1)
rc=$?
check_eq "parallel passing binaries exit 0" "0" "$rc"
check_eq "both binaries started concurrently (handshake file a)" "0" "$([ -f "$TMP/sync/started_a" ]; echo $?)"
check_eq "both binaries started concurrently (handshake file b)" "0" "$([ -f "$TMP/sync/started_b" ]; echo $?)"
check_contains "binary A gets exact cwd and CARGO_MANIFEST_DIR and pkg" "a cwd=$pkg_a_phys manifest=$TMP/pkg_a pkg=pkg_a" "$out"
check_contains "binary B gets exact cwd and CARGO_MANIFEST_DIR and pkg" "b cwd=$pkg_b_phys manifest=$TMP/pkg_b pkg=pkg-b" "$out"
check_contains "summary reports 2 ran, 0 failed" "2 ran, 0 failed" "$out"

# Also verify stdin mode (`-`).
rm -f "$TMP/sync/started_a" "$TMP/sync/started_b"
out=$(TEST_JOBS=2 bash "$RUNNER" - < "$TMP/pass.json" 2>&1)
rc=$?
check_eq "stdin mode exits 0" "0" "$rc"
check_contains "stdin mode runs both binaries" "2 ran, 0 failed" "$out"

# 4. When one binary fails (exit 1) and others pass, all binaries run, failure output is printed, and script exits non-zero.
cat > "$TMP/bin/pass1.sh" <<EOF
#!/usr/bin/env bash
echo "PASS_ONE_RAN"
touch "$TMP/ran_pass1"
exit 0
EOF
cat > "$TMP/bin/fail1.sh" <<EOF
#!/usr/bin/env bash
echo "FAIL_MARKER_ERR" >&2
touch "$TMP/ran_fail1"
exit 1
EOF
cat > "$TMP/bin/pass2.sh" <<EOF
#!/usr/bin/env bash
echo "PASS_TWO_RAN"
touch "$TMP/ran_pass2"
exit 0
EOF
chmod +x "$TMP/bin/pass1.sh" "$TMP/bin/fail1.sh" "$TMP/bin/pass2.sh"

cat > "$TMP/fail.json" <<EOF
{"reason":"compiler-artifact","package_id":"p1 0.1.0 (path+file:///p1)","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"pass1"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/pass1.sh")"}
{"reason":"compiler-artifact","package_id":"p2 0.1.0 (path+file:///p2)","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"fail1"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/fail1.sh")"}
{"reason":"compiler-artifact","package_id":"p3 0.1.0 (path+file:///p3)","manifest_path":"$(json_escape "$TMP/pkg_b/Cargo.toml")","target":{"name":"pass2"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/pass2.sh")"}
EOF

out=$(TEST_JOBS=2 bash "$RUNNER" "$TMP/fail.json" 2>&1)
rc=$?
[ "$rc" -ne 0 ]
check_eq "failing binary causes non-zero exit" "0" "$?"
check_eq "pass1 ran to completion" "0" "$([ -f "$TMP/ran_pass1" ]; echo $?)"
check_eq "fail1 ran to completion" "0" "$([ -f "$TMP/ran_fail1" ]; echo $?)"
check_eq "pass2 ran to completion" "0" "$([ -f "$TMP/ran_pass2" ]; echo $?)"
check_contains "failure output is printed" "FAIL_MARKER_ERR" "$out"
check_contains "passing output is also printed" "PASS_TWO_RAN" "$out"
check_contains "summary reports 3 ran, 1 failed" "3 ran, 1 failed" "$out"

# 5. Deduplicates identical executables and ignores non-test JSON lines / non-JSON lines.
cat > "$TMP/bin/count.sh" <<EOF
#!/usr/bin/env bash
echo "RUN" >> "$TMP/count.log"
EOF
chmod +x "$TMP/bin/count.sh"
: > "$TMP/count.log"

cat > "$TMP/dedup.json" <<EOF
warning: something on stdout
{"reason":"compiler-message","message":{"rendered":"ignore"}}
{"reason":"compiler-artifact","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"lib_only"},"profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"non_test_bin"},"profile":{"test":false},"executable":"$(json_escape "$TMP/bin/fail1.sh")"}
{"reason":"compiler-artifact","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"count_test"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/count.sh")"}
{"reason":"compiler-artifact","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"count_test"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin/count.sh")"}
{"reason":"build-finished","success":true}
EOF

out=$(TEST_JOBS=4 bash "$RUNNER" "$TMP/dedup.json" 2>&1)
rc=$?
check_eq "dedup run exits 0" "0" "$rc"
runs=$(wc -l < "$TMP/count.log" | tr -d ' ')
check_eq "duplicate executable ran exactly once" "1" "$runs"
check_contains "dedup summary reports 1 ran, 0 failed" "1 ran, 0 failed" "$out"

# 6. Spaces in manifest directory and executable path.
mkdir -p "$TMP/pkg with spaces" "$TMP/bin dir"
cat > "$TMP/bin dir/space test.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "space cwd=$(pwd -P) manifest=$CARGO_MANIFEST_DIR pkg=${CARGO_PKG_NAME:-}"
EOF
chmod +x "$TMP/bin dir/space test.sh"
space_phys=$(cd "$TMP/pkg with spaces" && pwd -P)
cat > "$TMP/spaces.json" <<EOF
{"reason":"compiler-artifact","package_id":"path+file:///repo/pkg%20with%20spaces#space-pkg@0.1.0","manifest_path":"$(json_escape "$TMP/pkg with spaces/Cargo.toml")","target":{"name":"space_test"},"profile":{"test":true},"executable":"$(json_escape "$TMP/bin dir/space test.sh")"}
EOF

out=$(TEST_JOBS=2 bash "$RUNNER" "$TMP/spaces.json" 2>&1)
rc=$?
check_eq "spaces in paths exit 0" "0" "$rc"
check_contains "spaces in paths preserve cwd, CARGO_MANIFEST_DIR, and pkg" "space cwd=$space_phys manifest=$TMP/pkg with spaces pkg=space-pkg" "$out"

# 7. Priority scheduling: slowest binaries (nekoterm, inband_suite, sftp_suite, keychain_unlock, keychain_split)
#    run before lower-priority binaries (keychain_hang, core_suite).
mkdir -p "$TMP/prio"
: > "$TMP/prio/order.log"
for name in nekoterm core_suite keychain_hang inband_suite sftp_suite keychain_unlock keychain_split; do
  cat > "$TMP/prio/$name.sh" <<EOF
#!/usr/bin/env bash
echo "$name" >> "$TMP/prio/order.log"
EOF
  chmod +x "$TMP/prio/$name.sh"
done

cat > "$TMP/prio.json" <<EOF
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm#nekoterm@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"nekoterm"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/nekoterm.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-core#nekoterm-core@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"core_suite"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/core_suite.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-store#nekoterm-store@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"keychain_hang"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/keychain_hang.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-core#nekoterm-core@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"inband_suite"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/inband_suite.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-core#nekoterm-core@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"sftp_suite"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/sftp_suite.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-store#nekoterm-store@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"keychain_unlock"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/keychain_unlock.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-store#nekoterm-store@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"keychain_split"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio/keychain_split.sh")"}
EOF

out=$(TEST_JOBS=1 bash "$RUNNER" "$TMP/prio.json" 2>&1)
rc=$?
check_eq "priority run exits 0" "0" "$rc"
got_order=$(tr '\n' ',' < "$TMP/prio/order.log" | sed 's/,$//')
check_eq "slowest binaries scheduled first" \
  "nekoterm,inband_suite,sftp_suite,keychain_unlock,keychain_split,keychain_hang,core_suite" \
  "$got_order"

# 8. nekoterm lib and bin targets appearing late in JSON (Cargo emits dependencies first)
#    still schedule ahead of shorter crates (keychain_hang, nekoterm_store, nekoterm_core, other).
mkdir -p "$TMP/prio_late"
: > "$TMP/prio_late/order.log"
for name in other nekoterm_core nekoterm_store keychain_hang nekoterm_lib nekoterm_bin; do
  cat > "$TMP/prio_late/$name.sh" <<EOF
#!/usr/bin/env bash
echo "$name" >> "$TMP/prio_late/order.log"
EOF
  chmod +x "$TMP/prio_late/$name.sh"
done

cat > "$TMP/prio_late.json" <<EOF
{"reason":"compiler-artifact","package_id":"path+file:///repo/other#other@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"other"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/other.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-core#nekoterm-core@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"nekoterm_core"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/nekoterm_core.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-store#nekoterm-store@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"nekoterm_store"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/nekoterm_store.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm-store#nekoterm-store@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"keychain_hang"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/keychain_hang.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm#nekoterm@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"nekoterm"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/nekoterm_lib.sh")"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/nekoterm#nekoterm@0.1.0","manifest_path":"$(json_escape "$TMP/pkg_a/Cargo.toml")","target":{"name":"nekoterm-bin"},"profile":{"test":true},"executable":"$(json_escape "$TMP/prio_late/nekoterm_bin.sh")"}
EOF

out=$(TEST_JOBS=1 bash "$RUNNER" "$TMP/prio_late.json" 2>&1)
rc=$?
check_eq "late nekoterm priority run exits 0" "0" "$rc"
got_late=$(tr '\n' ',' < "$TMP/prio_late/order.log" | sed 's/,$//')
check_eq "nekoterm lib and bin scheduled ahead of shorter crates" \
  "nekoterm_lib,nekoterm_bin,nekoterm_store,keychain_hang,nekoterm_core,other" \
  "$got_late"

exit "$fail"
