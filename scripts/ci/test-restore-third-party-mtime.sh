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

# Set up temp git repo with third_party/foo/a.txt and third_party/bar/b.txt.
REPO=$TMP/repo
mkdir -p "$REPO/third_party/foo" "$REPO/third_party/bar" "$REPO/sub"
printf 'foo v1\n' > "$REPO/third_party/foo/a.txt"
printf 'bar v1\n' > "$REPO/third_party/bar/b.txt"
(
  cd "$REPO"
  git init -q
  git config user.name "Test User"
  git config user.email "test@example.com"
  git add third_party
  git commit -qm "initial"
)

T1_EPOCH=$(TZ=UTC0 date -d '2026-06-01T12:00:00Z' +%s)
touch -d '2026-06-01T12:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"

# 1. Failed-build safety: running restore twice without stamp does NOT backdate and leaves no stamp.
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "1: restore on cold target leaves foo/a.txt untouched" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T1_EPOCH"
check "1: restore on cold target writes no foo stamp" test ! -e "$REPO/target/.ci-tree-stamp-foo"
check "1: restore on cold target writes no bar stamp" test ! -e "$REPO/target/.ci-tree-stamp-bar"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "1: second restore without stamp still leaves foo/a.txt untouched" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T1_EPOCH"
check "1: second restore without stamp still writes no foo stamp" test ! -e "$REPO/target/.ci-tree-stamp-foo"

# Simulated successful build followed by stamp.
touch -d '2026-06-01T12:01:00Z' "$REPO/target_placeholder"
mkdir -p "$REPO/target"
mv "$REPO/target_placeholder" "$REPO/target/artifact"
(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)

foo_tree1=$(git -C "$REPO" rev-parse HEAD:third_party/foo)
bar_tree1=$(git -C "$REPO" rev-parse HEAD:third_party/bar)
check "1: stamp creates foo stamp with matching tree hash" test "$(cat "$REPO/target/.ci-tree-stamp-foo")" = "$foo_tree1"
check "1: stamp creates bar stamp with matching tree hash" test "$(cat "$REPO/target/.ci-tree-stamp-bar")" = "$bar_tree1"
check "1: stamp leaves foo/a.txt mtime untouched" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T1_EPOCH"

# 2. Simulated checkout resets mtimes to now/future: restore backdates to fixed past epoch.
touch -d '2026-06-02T00:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)

check "2: foo/a.txt mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$FIXED_EPOCH"
check "2: bar/b.txt mtime restored to fixed epoch" test "$(mtime_of "$REPO/third_party/bar/b.txt")" = "$FIXED_EPOCH"
check "2: restored foo/a.txt is older than target/artifact" test "$REPO/third_party/foo/a.txt" -ot "$REPO/target/artifact"
check "2: restored bar/b.txt is older than target/artifact" test "$REPO/third_party/bar/b.txt" -ot "$REPO/target/artifact"

# 3. Modified & committed foo/a.txt: restore restores bar/b.txt, leaves foo/a.txt at new mtime, clears stale foo stamp; then stamp updates foo stamp.
printf 'foo v2\n' > "$REPO/third_party/foo/a.txt"
(
  cd "$REPO"
  git add third_party/foo/a.txt
  git commit -qm "update foo"
)
foo_tree2=$(git -C "$REPO" rev-parse HEAD:third_party/foo)
T3_EPOCH=$(TZ=UTC0 date -d '2026-06-03T00:00:00Z' +%s)
touch -d '2026-06-03T00:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "3: unchanged bar/b.txt restored to fixed epoch" test "$(mtime_of "$REPO/third_party/bar/b.txt")" = "$FIXED_EPOCH"
check "3: modified foo/a.txt left at new mtime" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T3_EPOCH"
check "3: stale foo stamp removed before build" test ! -e "$REPO/target/.ci-tree-stamp-foo"

# Simulated failed build on foo: a second restore must still leave foo/a.txt at T3_EPOCH.
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "3: repeat restore after failed build leaves foo/a.txt at new mtime" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T3_EPOCH"

# Simulated successful build -> stamp updates foo stamp.
(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)
check "3: stamp updates foo stamp to new tree hash" test "$(cat "$REPO/target/.ci-tree-stamp-foo")" = "$foo_tree2"

# 4. Dirty uncommitted edit in bar/b.txt: restore (and stamp) leave bar/b.txt at dirty mtime and remove bar's stamp.
printf 'bar dirty\n' > "$REPO/third_party/bar/b.txt"
T4_EPOCH=$(TZ=UTC0 date -d '2026-06-04T00:00:00Z' +%s)
touch -d '2026-06-04T00:00:00Z' "$REPO/third_party/bar/b.txt"

(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null)
check "4: dirty bar/b.txt left at dirty mtime" test "$(mtime_of "$REPO/third_party/bar/b.txt")" = "$T4_EPOCH"
check "4: dirty bar stamp removed by restore" test ! -e "$REPO/target/.ci-tree-stamp-bar"

(cd "$REPO" && bash "$SCRIPT" stamp target >/dev/null)
check "4: dirty bar stamp not written by stamp" test ! -e "$REPO/target/.ci-tree-stamp-bar"

git -C "$REPO" checkout -- third_party/bar/b.txt

# 5. Multi-target-dir mode: restore only backdates when EVERY passed target dir has a matching stamp.
T5_EPOCH=$(TZ=UTC0 date -d '2026-06-05T00:00:00Z' +%s)
touch -d '2026-06-05T00:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"
(cd "$REPO" && bash "$SCRIPT" restore target target2 >/dev/null)

check "5: multi-target partial miss leaves foo/a.txt at checkout mtime" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T5_EPOCH"
check "5: multi-target partial miss leaves bar/b.txt at checkout mtime" test "$(mtime_of "$REPO/third_party/bar/b.txt")" = "$T5_EPOCH"
check "5: multi-target restore does not create target2" test ! -e "$REPO/target2"

(cd "$REPO" && bash "$SCRIPT" stamp target target2 >/dev/null)
check "5: multi-target stamp writes target2 foo" test "$(cat "$REPO/target2/.ci-tree-stamp-foo")" = "$foo_tree2"
check "5: multi-target stamp writes target2 bar" test "$(cat "$REPO/target2/.ci-tree-stamp-bar")" = "$bar_tree1"
check "5: multi-target stamp writes target bar" test "$(cat "$REPO/target/.ci-tree-stamp-bar")" = "$bar_tree1"

touch -d '2026-06-06T00:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"
(cd "$REPO" && bash "$SCRIPT" restore target target2 >/dev/null)

check "5: multi-target full match restores foo/a.txt" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$FIXED_EPOCH"
check "5: multi-target full match restores bar/b.txt" test "$(mtime_of "$REPO/third_party/bar/b.txt")" = "$FIXED_EPOCH"

# 6. Untracked directory under third_party is ignored.
mkdir -p "$REPO/third_party/untracked"
printf 'untracked\n' > "$REPO/third_party/untracked/u.txt"
T6_EPOCH=$(TZ=UTC0 date -d '2026-06-07T00:00:00Z' +%s)
touch -d '2026-06-07T00:00:00Z' "$REPO/third_party/untracked/u.txt"
(cd "$REPO" && bash "$SCRIPT" restore target >/dev/null && bash "$SCRIPT" stamp target >/dev/null)
check "6: untracked dir gets no stamp" test ! -e "$REPO/target/.ci-tree-stamp-untracked"
check "6: untracked file mtime untouched" test "$(mtime_of "$REPO/third_party/untracked/u.txt")" = "$T6_EPOCH"

# 7. Subdirectory relative target path resolves relative to caller PWD, not repo root.
mkdir -p "$REPO/sub"
(cd "$REPO/sub" && bash "$SCRIPT" stamp ../subtarget >/dev/null)
check "7: sub-dir relative target stamped inside repo" test "$(cat "$REPO/subtarget/.ci-tree-stamp-foo")" = "$foo_tree2"
check "7: sub-dir relative target did not escape repo" test ! -e "$TMP/subtarget"

touch -d '2026-06-08T00:00:00Z' "$REPO/third_party/foo/a.txt" "$REPO/third_party/bar/b.txt"
(cd "$REPO/sub" && bash "$SCRIPT" restore ../subtarget >/dev/null)
check "7: sub-dir relative restore restores foo/a.txt" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$FIXED_EPOCH"

# 8. Empty target argument does not backdate any files.
T8_EPOCH=$(TZ=UTC0 date -d '2026-06-09T00:00:00Z' +%s)
touch -d '2026-06-09T00:00:00Z' "$REPO/third_party/foo/a.txt"
(cd "$REPO" && bash "$SCRIPT" restore "" >/dev/null)
check "8: empty target arg leaves foo/a.txt untouched" test "$(mtime_of "$REPO/third_party/foo/a.txt")" = "$T8_EPOCH"

# 9. Internal crates (crates/nekoterm-core, crates/nekoterm-store): stamp, restore, mismatch, dirty, no third_party.
CREPO=$TMP/crates-repo
mkdir -p "$CREPO/crates/nekoterm-core/src" "$CREPO/crates/nekoterm-store/src" "$CREPO/crates/nekoterm/src"
printf 'pub fn core() {}\n' > "$CREPO/crates/nekoterm-core/src/lib.rs"
printf 'pub fn store() {}\n' > "$CREPO/crates/nekoterm-store/src/lib.rs"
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
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-store/src/lib.rs" \
  "$CREPO/crates/nekoterm/src/main.rs"

# Cold restore must not backdate or create stamps (even without third_party/).
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: cold restore leaves nekoterm-core untouched" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C1_EPOCH"
check "9: cold restore leaves nekoterm-store untouched" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$C1_EPOCH"
check "9: cold restore writes no nekoterm-core stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core"
check "9: cold restore writes no nekoterm-store stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"

# Stamp writes unambiguous crate stamps and ignores crates/nekoterm.
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
core_tree1=$(git -C "$CREPO" rev-parse HEAD:crates/nekoterm-core)
store_tree1=$(git -C "$CREPO" rev-parse HEAD:crates/nekoterm-store)
check "9: stamp writes nekoterm-core stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_tree1"
check "9: stamp writes nekoterm-store stamp" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store")" = "$store_tree1"
check "9: stamp does not stamp crates/nekoterm" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm"

# Restore backdates nekoterm-core and nekoterm-store, leaving crates/nekoterm untouched.
touch -d '2026-07-02T00:00:00Z' \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-store/src/lib.rs" \
  "$CREPO/crates/nekoterm/src/main.rs"
C2_EPOCH=$(TZ=UTC0 date -d '2026-07-02T00:00:00Z' +%s)
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: restore backdates nekoterm-core" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$FIXED_EPOCH"
check "9: restore backdates nekoterm-store" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$FIXED_EPOCH"
check "9: restore leaves crates/nekoterm untouched" test "$(mtime_of "$CREPO/crates/nekoterm/src/main.rs")" = "$C2_EPOCH"

# Mismatch rebuild safety: commit edit to nekoterm-core; restore backdates store, keeps core mtime, clears stale stamp.
printf 'pub fn core() -> u32 { 2 }\n' > "$CREPO/crates/nekoterm-core/src/lib.rs"
(
  cd "$CREPO"
  git add crates/nekoterm-core/src/lib.rs
  git commit -qm "update core"
)
core_tree2=$(git -C "$CREPO" rev-parse HEAD:crates/nekoterm-core)
C3_EPOCH=$(TZ=UTC0 date -d '2026-07-03T00:00:00Z' +%s)
touch -d '2026-07-03T00:00:00Z' \
  "$CREPO/crates/nekoterm-core/src/lib.rs" \
  "$CREPO/crates/nekoterm-store/src/lib.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: mismatch restore backdates unchanged nekoterm-store" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$FIXED_EPOCH"
check "9: mismatch restore leaves modified nekoterm-core at checkout mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C3_EPOCH"
check "9: mismatch restore clears stale nekoterm-core stamp" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core"

# Repeat restore after simulated failed build still does not backdate nekoterm-core.
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: repeat restore leaves nekoterm-core at new mtime" test "$(mtime_of "$CREPO/crates/nekoterm-core/src/lib.rs")" = "$C3_EPOCH"

(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "9: stamp updates nekoterm-core stamp to new tree hash" test "$(cat "$CREPO/target/.ci-tree-stamp-crate-nekoterm-core")" = "$core_tree2"

# Dirty uncommitted edit in nekoterm-store: restore and stamp clear/skip its stamp and preserve dirty mtime.
printf 'pub fn store() -> u32 { 99 }\n' > "$CREPO/crates/nekoterm-store/src/lib.rs"
C4_EPOCH=$(TZ=UTC0 date -d '2026-07-04T00:00:00Z' +%s)
touch -d '2026-07-04T00:00:00Z' "$CREPO/crates/nekoterm-store/src/lib.rs"
(cd "$CREPO" && bash "$SCRIPT" restore target >/dev/null)
check "9: dirty nekoterm-store mtime preserved" test "$(mtime_of "$CREPO/crates/nekoterm-store/src/lib.rs")" = "$C4_EPOCH"
check "9: dirty nekoterm-store stamp cleared by restore" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"
(cd "$CREPO" && bash "$SCRIPT" stamp target >/dev/null)
check "9: dirty nekoterm-store not stamped" test ! -e "$CREPO/target/.ci-tree-stamp-crate-nekoterm-store"

exit "$fail"
