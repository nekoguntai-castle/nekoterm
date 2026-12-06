#!/usr/bin/env bash
# Unit tests for scripts/ci/restore-third-party-mtime.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SCRIPT=$ROOT/scripts/ci/restore-third-party-mtime.sh
FIXED_EPOCH=$(TZ=UTC0 date -d '2020-01-01T00:00:00Z' +%s)

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

fail=0
check() {
  local label=$1
  shift
  if "$@"; then
    echo "ok: $label"
  else
    echo "FAIL: $label"
    fail=1
  fi
}

mtime_of() {
  stat -c %Y "$1"
}

expected_stamp() {
  local repo=$1 d=$2
  local parts=() rel obj
  for rel in Cargo.toml build.rs src; do
    if obj=$(git -C "$repo" rev-parse --verify "HEAD:$d/$rel" 2>/dev/null); then
      parts+=("$rel=$obj")
    fi
  done
  (IFS=';'; printf '%s' "${parts[*]}")
}

expected_tests_stamp() {
  local repo=$1 d=$2 obj
  if obj=$(git -C "$repo" rev-parse --verify "HEAD:$d/tests" 2>/dev/null); then
    printf 'tests=%s' "$obj"
  fi
}

# 0. Subcommand validation and graceful exits when not in a git work tree or git is missing.
bad_rc=0
bash "$SCRIPT" invalid-cmd target >/dev/null 2>&1 || bad_rc=$?
check "0: unknown subcommand exits 2" test "$bad_rc" = "2"

mkdir -p "$TMP/non-git"
if (cd "$TMP/non-git" && bash "$SCRIPT" restore target >/dev/null); then
  echo "ok: non-git directory exits 0"
else
  echo "FAIL: non-git directory did not exit 0"
  fail=1
fi

mkdir -p "$TMP/no-git-bin"
if (cd "$TMP/non-git" && PATH="$TMP/no-git-bin" "$BASH" "$SCRIPT" restore target >/dev/null); then
  echo "ok: missing git exits 0"
else
  echo "FAIL: missing git did not exit 0"
  fail=1
fi

# Set up temp git repo with third_party/foo (Cargo.toml + src) and third_party/bar (Cargo.toml + build.rs + src).
REPO=$TMP/repo
mkdir -p "$REPO/third_party/foo/src" "$REPO/third_party/bar/src" "$REPO/sub"
printf '[package]\nname = "foo"\n' > "$REPO/third_party/foo/Cargo.toml"
printf 'pub fn foo() {}\n' > "$REPO/third_party/foo/src/lib.rs"
printf 'foo docs\n' > "$REPO/third_party/foo/README.md"
printf '[package]\nname = "bar"\n' > "$REPO/third_party/bar/Cargo.toml"
printf 'fn main() {}\n' > "$REPO/third_party/bar/build.rs"
printf 'pub fn bar() {}\n' > "$REPO/third_party/bar/src/lib.rs"
(
  cd "$REPO"
  git init -q
  git config user.name "Test User"
  git config user.email "test@example.com"
  git add third_party
  git commit -qm "initial"
)

T1_EPOCH=$(TZ=UTC0 date -d '2026-06-01T12:00:00Z' +%s)
touch -d '2026-06-01T12:00:00Z' \
  "$REPO/third_party/foo/Cargo.toml" \
  "$REPO/third_party/foo/src/lib.rs" \
  "$REPO/third_party/foo/README.md" \
  "$REPO/third_party/bar/Cargo.toml" \
  "$REPO/third_party/bar/build.rs" \
  "$REPO/third_party/bar/src/lib.rs"

# 1. Failed-build safety: running restore twice without stamp does NOT backdate and leaves no stamp.
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "1: restore on cold target leaves foo/src/lib.rs untouched" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T1_EPOCH"
check "1: restore on cold target writes no foo stamp" test ! -e "$REPO/target/.ci-tree-stamp-foo"
check "1: restore on cold target writes no bar stamp" test ! -e "$REPO/target/.ci-tree-stamp-bar"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "1: second restore without stamp still leaves foo/src/lib.rs untouched" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T1_EPOCH"
check "1: second restore without stamp still writes no foo stamp" test ! -e "$REPO/target/.ci-tree-stamp-foo"

# Simulated successful build followed by stamp.
touch -d '2026-06-01T12:01:00Z' "$REPO/target_placeholder"
mkdir -p "$REPO/target"
mv "$REPO/target_placeholder" "$REPO/target/artifact"
(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)

foo_stamp1=$(expected_stamp "$REPO" third_party/foo)
bar_stamp1=$(expected_stamp "$REPO" third_party/bar)
check "1: stamp creates foo stamp with matching compile-input hash" test "$(cat "$REPO/target/.ci-tree-stamp-foo")" = "$foo_stamp1"
check "1: stamp creates bar stamp with matching compile-input hash" test "$(cat "$REPO/target/.ci-tree-stamp-bar")" = "$bar_stamp1"
check "1: stamp leaves foo/src/lib.rs mtime untouched" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T1_EPOCH"

# 2. Simulated checkout resets mtimes to now/future: restore backdates compile inputs only.
T2_EPOCH=$(TZ=UTC0 date -d '2026-06-02T00:00:00Z' +%s)
touch -d '2026-06-02T00:00:00Z' \
  "$REPO/third_party/foo/Cargo.toml" \
  "$REPO/third_party/foo/src/lib.rs" \
  "$REPO/third_party/foo/README.md" \
  "$REPO/third_party/bar/Cargo.toml" \
  "$REPO/third_party/bar/build.rs" \
  "$REPO/third_party/bar/src/lib.rs"
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)

check "2: foo/Cargo.toml mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/foo/Cargo.toml")" = "$FIXED_EPOCH"
check "2: foo/src/lib.rs mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$FIXED_EPOCH"
check "2: foo/README.md left untouched (non-compile input)" test "$(mtime_of "$REPO/third_party/foo/README.md")" = "$T2_EPOCH"
check "2: bar/build.rs mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/bar/build.rs")" = "$FIXED_EPOCH"
check "2: bar/src/lib.rs mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/bar/src/lib.rs")" = "$FIXED_EPOCH"
check "2: restored foo/src/lib.rs is older than target/artifact" test "$REPO/third_party/foo/src/lib.rs" -ot "$REPO/target/artifact"
check "2: restored bar/src/lib.rs is older than target/artifact" test "$REPO/third_party/bar/src/lib.rs" -ot "$REPO/target/artifact"

# 3. Modified & committed foo/src/lib.rs: restore restores bar, leaves foo at new mtime, clears stale foo stamp; then stamp updates foo stamp.
printf 'pub fn foo() -> u32 { 2 }\n' > "$REPO/third_party/foo/src/lib.rs"
(
  cd "$REPO"
  git add third_party/foo/src/lib.rs
  git commit -qm "update foo"
)
foo_stamp2=$(expected_stamp "$REPO" third_party/foo)
T3_EPOCH=$(TZ=UTC0 date -d '2026-06-03T00:00:00Z' +%s)
touch -d '2026-06-03T00:00:00Z' \
  "$REPO/third_party/foo/Cargo.toml" \
  "$REPO/third_party/foo/src/lib.rs" \
  "$REPO/third_party/bar/src/lib.rs"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "3: unchanged bar/src/lib.rs restored to fixed epoch" test "$(mtime_of "$REPO/third_party/bar/src/lib.rs")" = "$FIXED_EPOCH"
check "3: modified foo/src/lib.rs left at new mtime" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T3_EPOCH"
check "3: stale foo stamp removed before build" test ! -e "$REPO/target/.ci-tree-stamp-foo"

# Simulated failed build on foo: a second restore must still leave foo/src/lib.rs at T3_EPOCH.
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "3: repeat restore after failed build leaves foo/src/lib.rs at new mtime" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T3_EPOCH"

# Simulated successful build -> stamp updates foo stamp.
(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)
check "3: stamp updates foo stamp to new compile-input hash" test "$(cat "$REPO/target/.ci-tree-stamp-foo")" = "$foo_stamp2"

# 4. Dirty uncommitted edit in bar/build.rs: restore (and stamp) leave bar at dirty mtime and remove bar's stamp.
printf 'fn main() { println!("dirty"); }\n' > "$REPO/third_party/bar/build.rs"
T4_EPOCH=$(TZ=UTC0 date -d '2026-06-04T00:00:00Z' +%s)
touch -d '2026-06-04T00:00:00Z' "$REPO/third_party/bar/build.rs" "$REPO/third_party/bar/src/lib.rs"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "4: dirty bar/build.rs left at dirty mtime" test "$(mtime_of "$REPO/third_party/bar/build.rs")" = "$T4_EPOCH"
check "4: dirty bar stamp removed by restore" test ! -e "$REPO/target/.ci-tree-stamp-bar"

(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)
check "4: dirty bar stamp not written by stamp" test ! -e "$REPO/target/.ci-tree-stamp-bar"

git -C "$REPO" checkout -- third_party/bar/build.rs

# 5. Multi-target-dir mode: restore only backdates when EVERY passed target dir has a matching stamp.
T5_EPOCH=$(TZ=UTC0 date -d '2026-06-05T00:00:00Z' +%s)
touch -d '2026-06-05T00:00:00Z' "$REPO/third_party/foo/src/lib.rs" "$REPO/third_party/bar/src/lib.rs"
(cd "$REPO" && bash "$SCRIPT" restore target target2 >/dev/null)

check "5: multi-target partial miss leaves foo/src/lib.rs at checkout mtime" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T5_EPOCH"
check "5: multi-target partial miss leaves bar/src/lib.rs at checkout mtime" test "$(mtime_of "$REPO/third_party/bar/src/lib.rs")" = "$T5_EPOCH"
check "5: multi-target restore does not create target2" test ! -e "$REPO/target2"

(cd "$REPO" && bash "$SCRIPT" stamp target target2 >/dev/null)
check "5: multi-target stamp writes target2 foo" test "$(cat "$REPO/target2/.ci-tree-stamp-foo")" = "$foo_stamp2"
check "5: multi-target stamp writes target2 bar" test "$(cat "$REPO/target2/.ci-tree-stamp-bar")" = "$bar_stamp1"
check "5: multi-target stamp writes target bar" test "$(cat "$REPO/target/.ci-tree-stamp-bar")" = "$bar_stamp1"

touch -d '2026-06-06T00:00:00Z' "$REPO/third_party/foo/src/lib.rs" "$REPO/third_party/bar/src/lib.rs"
(cd "$REPO" && bash "$SCRIPT" restore target target2 >/dev/null)

check "5: multi-target full match restores foo/src/lib.rs" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$FIXED_EPOCH"
check "5: multi-target full match restores bar/src/lib.rs" test "$(mtime_of "$REPO/third_party/bar/src/lib.rs")" = "$FIXED_EPOCH"

# 6. Untracked directory under third_party is ignored.
mkdir -p "$REPO/third_party/untracked/src"
printf 'untracked\n' > "$REPO/third_party/untracked/src/lib.rs"
T6_EPOCH=$(TZ=UTC0 date -d '2026-06-07T00:00:00Z' +%s)
touch -d '2026-06-07T00:00:00Z' "$REPO/third_party/untracked/src/lib.rs"
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null && bash "$SCRIPT" stamp target >/dev/null)
check "6: untracked dir gets no stamp" test ! -e "$REPO/target/.ci-tree-stamp-untracked"
check "6: untracked file mtime untouched" test "$(mtime_of "$REPO/third_party/untracked/src/lib.rs")" = "$T6_EPOCH"

# 7. Subdirectory relative target path resolves relative to caller PWD, not repo root.
mkdir -p "$REPO/sub"
(cd "$REPO/sub" && bash "$SCRIPT" stamp ../subtarget >/dev/null)
check "7: sub-dir relative target stamped inside repo" test "$(cat "$REPO/subtarget/.ci-tree-stamp-foo")" = "$foo_stamp2"
check "7: sub-dir relative target did not escape repo" test ! -e "$TMP/subtarget"

touch -d '2026-06-08T00:00:00Z' "$REPO/third_party/foo/src/lib.rs" "$REPO/third_party/bar/src/lib.rs"
(cd "$REPO/sub" && bash "$SCRIPT" restore ../subtarget >/dev/null)
check "7: sub-dir relative restore restores foo/src/lib.rs" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$FIXED_EPOCH"

# 8. Empty target argument does not backdate any files.
T8_EPOCH=$(TZ=UTC0 date -d '2026-06-09T00:00:00Z' +%s)
touch -d '2026-06-09T00:00:00Z' "$REPO/third_party/foo/src/lib.rs"
(cd "$REPO" && bash "$SCRIPT" restore "" >/dev/null)
check "8: empty target arg leaves foo/src/lib.rs untouched" test "$(mtime_of "$REPO/third_party/foo/src/lib.rs")" = "$T8_EPOCH"

# 9. Internal crates (crates/nekoterm-core, crates/nekoterm-store, crates/nekoterm-ui): stamp, restore, mismatch, dirty, no third_party,
#    and non-compile inputs (tests/, README.md) do NOT invalidate compile-input stamps.
CREPO=$TMP/crates-repo
mkdir -p "$CREPO/crates/nekoterm-core/src" "$CREPO/crates/nekoterm-core/tests" \
  "$CREPO/crates/nekoterm-store/src" "$CREPO/crates/nekoterm-ui/src" "$CREPO/crates/nekoterm/src"
printf '[package]\nname = "nekoterm-core"\n' > "$CREPO/crates/nekoterm-core/Cargo.toml"
printf 'pub fn core() {}\n' > "$CREPO/crates/nekoterm-core/src/lib.rs"
printf '#[test] fn t() {}\n' > "$CREPO/crates/nekoterm-core/tests/foo.rs"
printf '# core\n' > "$CREPO/crates/nekoterm-core/README.md"
printf '[package]\nname = "nekoterm-store"\n' > "$CREPO/crates/nekoterm-store/Cargo.toml"
printf 'pub fn store() {}\n' > "$CREPO/crates/nekoterm-store/src/lib.rs"
printf '[package]\nname = "nekoterm-ui"\n' > "$CREPO/crates/nekoterm-ui/Cargo.toml"
printf 'pub fn ui() {}\n' > "$CREPO/crates/nekoterm-ui/src/lib.rs"
printf '[package]\nname = "nekoterm"\n' > "$CREPO/crates/nekoterm/Cargo.toml"
printf 'fn main() {}\n' > "$CREPO/crates/nekoterm/src/main.rs"
(
  cd "$CREPO"
  git init -q
  git config user.name "Test User"
  git config user.email "test@example.com"
  git add crates
  git commit -qm "initial crates"
)

C1_EPOCH=$(TZ=UTC0 date -d '2026-07-01T12:00:00Z' +%s)
touch -d '2026-07-01T12:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-core/tests/foo.rs" \
  "$CREPO/crates/nekoterm-core/README.md" \
  "$CREPO/crates/nekoterm-store/Cargo.toml" \
  "$CREPO/crates/nekoterm-store/src/lib.rs" \
  "$CREPO/crates/nekoterm-ui/Cargo.toml" \
  "$CREPO/crates/nekoterm-ui/src/lib.rs" \
  "$CREPO/crates/nekoterm/src/main.rs"

# Cold restore must not backdate or create stamps (even without third_party/).
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: cold restore leaves nekoterm-core untouched" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C1_EPOCH"
check "9: cold restore leaves nekoterm-core/tests/foo.rs untouched" test "$(mtime_of "$CREPO/crates/nekoterm-core/tests/foo.rs")" = "$C1_EPOCH"
check "9: cold restore leaves nekoterm-store untouched" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$C1_EPOCH"
check "9: cold restore leaves nekoterm-ui untouched" test "$(mtime_of "$CREPO/crates/nekoterm-ui/src/lib.rs")" = "$C1_EPOCH"
check "9: cold restore writes no nekoterm-core stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core"
check "9: cold restore writes no nekoterm-core tests stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core"
check "9: cold restore writes no nekoterm-store stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"
check "9: cold restore writes no nekoterm-ui stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-ui"

# Stamp writes unambiguous crate and tests stamps and ignores crates/nekoterm.
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
core_stamp1=$(expected_stamp "$CREPO" crates/nekoterm-core)
core_tests_stamp1=$(expected_tests_stamp "$CREPO" crates/nekoterm-core)
store_stamp1=$(expected_stamp "$CREPO" crates/nekoterm-store)
ui_stamp1=$(expected_stamp "$CREPO" crates/nekoterm-ui)
check "9: stamp writes nekoterm-core stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_stamp1"
check "9: stamp writes nekoterm-core tests stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core")" = "$core_tests_stamp1"
check "9: stamp writes nekoterm-store stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store")" = "$store_stamp1"
check "9: stamp writes nekoterm-ui stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-ui")" = "$ui_stamp1"
check "9: stamp writes no nekoterm-store tests stamp when absent" test ! -e "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-store"
check "9: stamp does not stamp crates/nekoterm" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm"

# Restore backdates nekoterm-core (Cargo.toml + src + unchanged tests/), nekoterm-store, and nekoterm-ui, leaving README.md and crates/nekoterm untouched.
C2_EPOCH=$(TZ=UTC0 date -d '2026-07-02T00:00:00Z' +%s)
touch -d '2026-07-02T00:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-core/tests/foo.rs" \
  "$CREPO/crates/nekoterm-core/README.md" \
  "$CREPO/crates/nekoterm-store/Cargo.toml" \
  "$CREPO/crates/nekoterm-store/src/lib.rs" \
  "$CREPO/crates/nekoterm-ui/Cargo.toml" \
  "$CREPO/crates/nekoterm-ui/src/lib.rs" \
  "$CREPO/crates/nekoterm/src/main.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: restore backdates nekoterm-core/Cargo.toml" test "$(mtime_of "$CREPO/crates/nekoterm-core/Cargo.toml")" = "$FIXED_EPOCH"
check "9: restore backdates nekoterm-core/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$FIXED_EPOCH"
check "9: restore backdates unchanged nekoterm-core/tests/foo.rs" test "$(mtime_of "$CREPO/crates/nekoterm-core/tests/foo.rs")" = "$FIXED_EPOCH"
check "9: restore leaves nekoterm-core/README.md untouched" test "$(mtime_of "$CREPO/crates/nekoterm-core/README.md")" = "$C2_EPOCH"
check "9: restore backdates nekoterm-store/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$FIXED_EPOCH"
check "9: restore backdates nekoterm-ui/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-ui/src/lib.rs")" = "$FIXED_EPOCH"
check "9: restore leaves crates/nekoterm untouched" test "$(mtime_of "$CREPO/crates/nekoterm/src/main.rs")" = "$C2_EPOCH"

# 10. Non-compile-input edits (committed AND uncommitted) to tests/ and README.md do NOT break restoring Cargo.toml & src/,
#     while modified tests/ retains checkout mtime and clears only the tests stamp.
printf '#[test] fn t() { assert!(true); }\n' > "$CREPO/crates/nekoterm-core/tests/foo.rs"
printf '# updated readme\n' > "$CREPO/crates/nekoterm-core/README.md"
(
  cd "$CREPO"
  git add crates/nekoterm-core/tests/foo.rs crates/nekoterm-core/README.md
  git commit -qm "update core tests and readme"
)
core_tests_stamp2=$(expected_tests_stamp "$CREPO" crates/nekoterm-core)
# Also leave an uncommitted edit in README.md to verify dirty non-compile files do not clear the stamp.
printf 'extra uncommitted doc line\n' >> "$CREPO/crates/nekoterm-core/README.md"
C2B_EPOCH=$(TZ=UTC0 date -d '2026-07-02T12:00:00Z' +%s)
touch -d '2026-07-02T12:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-core/tests/foo.rs" \
  "$CREPO/crates/nekoterm-core/README.md"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "10: tests/README edits still allow restoring nekoterm-core/Cargo.toml" test "$(mtime_of "$CREPO/crates/nekoterm-core/Cargo.toml")" = "$FIXED_EPOCH"
check "10: tests/README edits still allow restoring nekoterm-core/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$FIXED_EPOCH"
check "10: modified tests/foo.rs retains checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/tests/foo.rs")" = "$C2B_EPOCH"
check "10: stale nekoterm-core tests stamp cleared" test ! -e "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core"
check "10: README.md retains checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/README.md")" = "$C2B_EPOCH"
check "10: nekoterm-core stamp still intact" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_stamp1"
git -C "$CREPO" checkout -- crates/nekoterm-core/README.md

# Re-stamping after modified tests/ updates only the tests stamp and restores tests/ on next checkout.
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "10: stamp updates nekoterm-core tests stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core")" = "$core_tests_stamp2"
touch -d '2026-07-02T18:00:00Z' "$CREPO/crates/nekoterm-core/tests/foo.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "10: restore backdates updated tests/foo.rs once re-stamped" test "$(mtime_of "$CREPO/crates/nekoterm-core/tests/foo.rs")" = "$FIXED_EPOCH"

# 11. Mismatch rebuild safety: commit edit to nekoterm-core/src/lib.rs; restore backdates store, keeps core mtime, clears stale stamp.
printf 'pub fn core() -> u32 { 2 }\n' > "$CREPO/crates/nekoterm-core/src/lib.rs"
(
  cd "$CREPO"
  git add crates/nekoterm-core/src/lib.rs
  git commit -qm "update core src"
)
core_stamp2=$(expected_stamp "$CREPO" crates/nekoterm-core)
C3_EPOCH=$(TZ=UTC0 date -d '2026-07-03T00:00:00Z' +%s)
touch -d '2026-07-03T00:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-store/src/lib.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "11: mismatch restore backdates unchanged nekoterm-store" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$FIXED_EPOCH"
check "11: mismatch restore leaves modified nekoterm-core/src/lib.rs at checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C3_EPOCH"
check "11: mismatch restore leaves nekoterm-core/Cargo.toml at checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/Cargo.toml")" = "$C3_EPOCH"
check "11: mismatch restore clears stale nekoterm-core stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core"

# Repeat restore after simulated failed build still does not backdate nekoterm-core.
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "11: repeat restore leaves nekoterm-core at new mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C3_EPOCH"

(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "11: stamp updates nekoterm-core stamp to new hash" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_stamp2"

# Commit edit to nekoterm-core/Cargo.toml: also invalidates the stamp.
printf '# comment\n' >> "$CREPO/crates/nekoterm-core/Cargo.toml"
(
  cd "$CREPO"
  git add crates/nekoterm-core/Cargo.toml
  git commit -qm "update core Cargo.toml"
)
core_stamp3=$(expected_stamp "$CREPO" crates/nekoterm-core)
C3B_EPOCH=$(TZ=UTC0 date -d '2026-07-03T12:00:00Z' +%s)
touch -d '2026-07-03T12:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "11: Cargo.toml edit invalidates nekoterm-core stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core"
check "11: Cargo.toml edit leaves nekoterm-core/src/lib.rs at checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C3B_EPOCH"
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "11: stamp updates nekoterm-core stamp after Cargo.toml edit" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_stamp3"

# 12. Dirty uncommitted edit in nekoterm-store/src/lib.rs: restore and stamp clear/skip its stamp and preserve dirty mtime.
printf 'pub fn store() -> u32 { 99 }\n' > "$CREPO/crates/nekoterm-store/src/lib.rs"
C4_EPOCH=$(TZ=UTC0 date -d '2026-07-04T00:00:00Z' +%s)
touch -d '2026-07-04T00:00:00Z' "$CREPO/crates/nekoterm-store/src/lib.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "12: dirty nekoterm-store mtime preserved" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$C4_EPOCH"
check "12: dirty nekoterm-store stamp cleared by restore" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "12: dirty nekoterm-store not stamped" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"
git -C "$CREPO" checkout -- crates/nekoterm-store/src/lib.rs

# 13. Dirty uncommitted edit in nekoterm-core/tests/ clears ONLY the tests stamp and leaves Cargo.toml/src/ intact.
printf '// dirty test edit\n' >> "$CREPO/crates/nekoterm-core/tests/foo.rs"
C5_EPOCH=$(TZ=UTC0 date -d '2026-07-05T00:00:00Z' +%s)
touch -d '2026-07-05T00:00:00Z' \
  "$CREPO/crates/nekoterm-core/Cargo.toml" \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-core/tests/foo.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "13: dirty tests/foo.rs mtime preserved" test "$(mtime_of "$CREPO/crates/nekoterm-core/tests/foo.rs")" = "$C5_EPOCH"
check "13: dirty tests stamp cleared by restore" test ! -e "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core"
check "13: dirty tests/ still restores nekoterm-core/Cargo.toml" test "$(mtime_of "$CREPO/crates/nekoterm-core/Cargo.toml")" = "$FIXED_EPOCH"
check "13: dirty tests/ still restores nekoterm-core/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$FIXED_EPOCH"
check "13: dirty tests/ leaves nekoterm-core crate stamp intact" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_stamp3"
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "13: dirty tests/ not stamped" test ! -e "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-core"
git -C "$CREPO" checkout -- crates/nekoterm-core/tests/foo.rs

# 14. nekoterm-store/tests/ (including subdirectories) is stamped and restored independently.
mkdir -p "$CREPO/crates/nekoterm-store/tests/support"
printf 'pub fn helper() {}\n' > "$CREPO/crates/nekoterm-store/tests/support/mod.rs"
printf '#[test] fn s() {}\n' > "$CREPO/crates/nekoterm-store/tests/store_test.rs"
(
  cd "$CREPO"
  git add crates/nekoterm-store/tests
  git commit -qm "add store tests"
)
store_tests_stamp1=$(expected_tests_stamp "$CREPO" crates/nekoterm-store)
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "14: stamp writes nekoterm-store tests stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-tests-nekoterm-store")" = "$store_tests_stamp1"
C6_EPOCH=$(TZ=UTC0 date -d '2026-07-06T00:00:00Z' +%s)
touch -d '2026-07-06T00:00:00Z' \
  "$CREPO/crates/nekoterm-store/src/lib.rs" \
  "$CREPO/crates/nekoterm-store/tests/store_test.rs" \
  "$CREPO/crates/nekoterm-store/tests/support/mod.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "14: restore backdates nekoterm-store/tests/store_test.rs" test "$(mtime_of "$CREPO/crates/nekoterm-store/tests/store_test.rs")" = "$FIXED_EPOCH"
check "14: restore backdates nested nekoterm-store/tests/support/mod.rs" test "$(mtime_of "$CREPO/crates/nekoterm-store/tests/support/mod.rs")" = "$FIXED_EPOCH"
check "14: restore backdates nekoterm-store/src/lib.rs" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$FIXED_EPOCH"
test "$C6_EPOCH" != "$FIXED_EPOCH"

exit "$fail"
