#!/usr/bin/env bash
# Drift guard: verify all cache-invalidating inputs stay in sync between
# .forgejo/workflows/ci.yml and .forgejo/workflows/cache-warm.yml, and that
# cache-warm.yml's on.push.paths covers every hashFiles(...) input and itself.
#
# Usage:
#   scripts/ci/test-cache-keys-match.sh                # check repo files + run regression tests
#   scripts/ci/test-cache-keys-match.sh <ci> <warm>    # check a specific workflow pair
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)

extract_cache_tuples() {
  awk '
    function trim(s) {
      sub(/^[[:space:]]+/, "", s)
      sub(/[[:space:]]+$/, "", s)
      return s
    }
    function flush_step() {
      if (in_cache) {
        printf "path=%s|key=%s|restore-keys=%s\n", path_val, key_val, rk_val
      }
      in_cache = 0
      path_val = ""
      key_val = ""
      rk_val = ""
      field = ""
      field_indent = -1
    }
    function append_val(cur, item) {
      return (cur == "") ? item : (cur "," item)
    }
    {
      raw = $0
      sub(/\r$/, "", raw)
      if (raw ~ /^[[:space:]]*$/ || raw ~ /^[[:space:]]*#/) {
        next
      }
      if (raw ~ /^[^[:space:]]/ || raw ~ /^  [A-Za-z0-9_-]+:/) {
        flush_step()
        next
      }
      if (raw ~ /^[[:space:]]*-[[:space:]]+/) {
        flush_step()
        if (raw ~ /actions\/cache@/) {
          in_cache = 1
        }
        next
      }
      if (raw ~ /^[[:space:]]*uses:[[:space:]]*.*actions\/cache@/) {
        in_cache = 1
        next
      }
      if (!in_cache) {
        next
      }
      match(raw, /[^ ]/)
      indent = RSTART - 1
      t = trim(raw)
      if (field != "" && indent > field_indent) {
        if (field == "path") path_val = append_val(path_val, t)
        else if (field == "key") key_val = append_val(key_val, t)
        else if (field == "rk") rk_val = append_val(rk_val, t)
        next
      }
      field = ""
      field_indent = -1
      if (t ~ /^path:[[:space:]]*/) {
        val = t
        sub(/^path:[[:space:]]*/, "", val)
        val = trim(val)
        if (val == "|" || val == ">" || val == "|-" || val == ">-") {
          field = "path"
          field_indent = indent
        } else {
          path_val = val
        }
      } else if (t ~ /^key:[[:space:]]*/) {
        val = t
        sub(/^key:[[:space:]]*/, "", val)
        val = trim(val)
        if (val == "|" || val == ">" || val == "|-" || val == ">-") {
          field = "key"
          field_indent = indent
        } else {
          key_val = val
        }
      } else if (t ~ /^restore-keys:[[:space:]]*/) {
        val = t
        sub(/^restore-keys:[[:space:]]*/, "", val)
        val = trim(val)
        if (val == "|" || val == ">" || val == "|-" || val == ">-") {
          field = "rk"
          field_indent = indent
        } else {
          rk_val = val
        }
      }
    }
    END {
      flush_step()
    }
  ' "$1" | LC_ALL=C sort
}

extract_cargo_env() {
  awk '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    /^env:/ { in_env = 1; next }
    /^[^[:space:]#]/ { in_env = 0 }
    in_env && /^[[:space:]]+(CARGO_PROFILE_[A-Za-z0-9_]+|CARGO_INCREMENTAL):/ {
      sub(/^[[:space:]]+/, "", raw)
      sub(/[[:space:]]+$/, "", raw)
      print raw
    }
  ' "$1" | LC_ALL=C sort
}

extract_job_attr() {
  local file=$1 job=$2 attr=$3
  awk -v job="$job" -v attr="$attr" '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    /^jobs:/ { in_jobs = 1; next }
    in_jobs && /^[^[:space:]#]/ { in_jobs = 0; in_job = 0 }
    in_jobs && /^  [A-Za-z0-9_-]+:/ {
      name = raw
      sub(/^  /, "", name)
      sub(/:.*/, "", name)
      in_job = (name == job)
      in_container = 0
      in_env = 0
      in_steps = 0
      next
    }
    in_job {
      if (raw ~ /^    steps:/) {
        in_steps = 1
        in_container = 0
        in_env = 0
        next
      }
      if (in_steps) {
        next
      }
      if (raw ~ /^    [A-Za-z0-9_-]+:/) {
        in_container = (raw ~ /^    container:/)
        in_env = (raw ~ /^    env:/)
        next
      }
      if (attr == "image" && in_container && raw ~ /^      image:[[:space:]]*/) {
        sub(/^      image:[[:space:]]*/, "", raw)
        sub(/[[:space:]]+$/, "", raw)
        print raw
        exit
      }
      if (attr == "rustflags" && in_env && raw ~ /^      RUSTFLAGS:[[:space:]]*/) {
        sub(/^      RUSTFLAGS:[[:space:]]*/, "", raw)
        sub(/[[:space:]]+$/, "", raw)
        print raw
        exit
      }
    }
  ' "$file"
}

extract_push_paths() {
  awk '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    /^on:/ { in_on = 1; in_push = 0; in_paths = 0; next }
    in_on && /^[^[:space:]#]/ { in_on = 0; in_push = 0; in_paths = 0 }
    in_on && /^  push:/ { in_push = 1; in_paths = 0; next }
    in_on && /^  [A-Za-z0-9_-]+:/ && !/^  push:/ { in_push = 0; in_paths = 0 }
    in_push && /^    paths:/ { in_paths = 1; next }
    in_push && /^    [A-Za-z0-9_-]+:/ && !/^    paths:/ { in_paths = 0 }
    in_paths && /^      -[[:space:]]+/ {
      p = raw
      sub(/^      -[[:space:]]+/, "", p)
      sub(/[[:space:]]*$/, "", p)
      gsub(/^["'\'']|["'\'']$/, "", p)
      if (p != "") print p
    }
  ' "$1" | LC_ALL=C sort -u
}

extract_hashfiles_paths() {
  awk '
    {
      s = $0
      sub(/\r$/, "", s)
      while (match(s, /hashFiles\([^)]*\)/)) {
        args = substr(s, RSTART + 10, RLENGTH - 11)
        s = substr(s, RSTART + RLENGTH)
        while (match(args, /'\''[^'\'']*'\''|"[^"]*"/)) {
          p = substr(args, RSTART + 1, RLENGTH - 2)
          args = substr(args, RSTART + RLENGTH)
          if (p != "") print p
        }
      }
    }
  ' "$1" | LC_ALL=C sort -u
}

check_pair() {
  local ci_yml=$1 warm_yml=$2
  local fail=0

  [ -f "$ci_yml" ] || { echo "FAIL: missing $ci_yml" >&2; return 1; }
  [ -f "$warm_yml" ] || { echo "FAIL: missing $warm_yml" >&2; return 1; }

  # a. Bidirectional cache tuple equality: (path, key, restore-keys).
  local ci_tuples warm_tuples
  ci_tuples=$(extract_cache_tuples "$ci_yml")
  warm_tuples=$(extract_cache_tuples "$warm_yml")

  if [ -z "$ci_tuples" ]; then
    echo "FAIL: extracted 0 actions/cache tuples from $ci_yml"
    fail=1
  elif [ "$ci_tuples" != "$warm_tuples" ]; then
    echo "FAIL: actions/cache (path, key, restore-keys) tuples differ between $ci_yml and $warm_yml"
    diff -u <(printf '%s\n' "$ci_tuples") <(printf '%s\n' "$warm_tuples") || true
    fail=1
  else
    echo "ok: actions/cache (path, key, restore-keys) tuples match ($(printf '%s\n' "$ci_tuples" | wc -l | tr -d ' ') entries)"
  fi

  # b. Top-level CARGO_PROFILE_* and CARGO_INCREMENTAL env vars.
  local ci_env warm_env
  ci_env=$(extract_cargo_env "$ci_yml")
  warm_env=$(extract_cargo_env "$warm_yml")

  if [ -z "$ci_env" ]; then
    echo "FAIL: extracted 0 CARGO_PROFILE_*/CARGO_INCREMENTAL env vars from $ci_yml"
    fail=1
  elif [ "$ci_env" != "$warm_env" ]; then
    echo "FAIL: CARGO_PROFILE_*/CARGO_INCREMENTAL env vars differ between $ci_yml and $warm_yml"
    diff -u <(printf '%s\n' "$ci_env") <(printf '%s\n' "$warm_env") || true
    fail=1
  else
    echo "ok: CARGO_PROFILE_* and CARGO_INCREMENTAL match"
  fi

  # c & d. Container images and job-level RUSTFLAGS for every warmed job pair.
  local pair warm_job ci_job ci_img warm_img ci_rf warm_rf
  for pair in \
    "warm-lint:lint" \
    "warm-build:build" \
    "warm-test:test" \
    "warm-e2e-hooks:e2e" \
    "warm-docker:docker" \
    "warm-cross-windows:cross-windows"
  do
    warm_job=${pair%%:*}
    ci_job=${pair#*:}

    ci_img=$(extract_job_attr "$ci_yml" "$ci_job" image)
    warm_img=$(extract_job_attr "$warm_yml" "$warm_job" image)
    if [ -z "$ci_img" ] || [ -z "$warm_img" ] || [ "$ci_img" != "$warm_img" ]; then
      echo "FAIL: container image mismatch for $warm_job ($warm_img) vs $ci_job ($ci_img)"
      fail=1
    else
      echo "ok: container image matches for $warm_job <-> $ci_job"
    fi

    ci_rf=$(extract_job_attr "$ci_yml" "$ci_job" rustflags)
    warm_rf=$(extract_job_attr "$warm_yml" "$warm_job" rustflags)
    if [ "$ci_rf" != "$warm_rf" ]; then
      echo "FAIL: job-level RUSTFLAGS mismatch for $warm_job ($warm_rf) vs $ci_job ($ci_rf)"
      fail=1
    else
      echo "ok: job-level RUSTFLAGS matches for $warm_job <-> $ci_job"
    fi
  done

  # e. Every literal path inside hashFiles(...) in cache-warm.yml and cache-warm.yml itself
  #    must appear under on.push.paths in cache-warm.yml.
  local push_paths hash_paths p checked=0
  push_paths=$(extract_push_paths "$warm_yml")
  hash_paths=$(extract_hashfiles_paths "$warm_yml")

  if [ -z "$hash_paths" ]; then
    echo "FAIL: extracted 0 hashFiles(...) paths from $warm_yml"
    fail=1
  else
    while IFS= read -r p; do
      [ -n "$p" ] || continue
      checked=$((checked + 1))
      if printf '%s\n' "$push_paths" | grep -qxF "$p"; then
        echo "ok: on.push.paths covers $p"
      else
        echo "FAIL: $warm_yml on.push.paths missing $p"
        fail=1
      fi
    done < <(printf '%s\n.forgejo/workflows/cache-warm.yml\n' "$hash_paths" | LC_ALL=C sort -u)
    [ "$checked" -gt 0 ] || { echo "FAIL: checked 0 push paths"; fail=1; }
  fi

  return "$fail"
}

TMP_DIR=""
cleanup() {
  [ -z "$TMP_DIR" ] || rm -rf "$TMP_DIR"
}
trap cleanup EXIT

run_negative_tests() {
  local ci_src=$1 warm_src=$2
  local tmp fail=0
  TMP_DIR=$(mktemp -d)
  tmp=$TMP_DIR

  expect_fail() {
    local label=$1 tci=$2 twarm=$3 want=$4
    local out rc=0
    out=$(check_pair "$tci" "$twarm" 2>&1) || rc=$?
    if [ "$rc" -eq 0 ]; then
      echo "FAIL: negative test '$label' unexpectedly passed"
      fail=1
    elif ! printf '%s\n' "$out" | grep -qF "$want"; then
      echo "FAIL: negative test '$label' failed for unexpected reason (expected '$want'):"
      printf '%s\n' "$out"
      fail=1
    else
      echo "ok: negative test '$label' failed as expected"
    fi
  }

  # 1. Extra stale cache key in cache-warm.yml.
  cp "$ci_src" "$tmp/ci1.yml"
  cp "$warm_src" "$tmp/warm1.yml"
  cat >> "$tmp/warm1.yml" <<'EOF'
      - name: Extra stale cache
        uses: https://data.forgejo.org/actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6
        with:
          path: target-stale
          key: ${{ runner.os }}-stale-v1-${{ hashFiles('Cargo.lock') }}
EOF
  expect_fail "extra stale cache key in cache-warm.yml" "$tmp/ci1.yml" "$tmp/warm1.yml" \
    "actions/cache (path, key, restore-keys) tuples differ"

  # 2. Mismatched path: or restore-keys:.
  cp "$ci_src" "$tmp/ci2.yml"
  sed 's/trixie-lint-v3-/trixie-lint-v99-/' "$warm_src" > "$tmp/warm2.yml"
  ! cmp -s "$warm_src" "$tmp/warm2.yml" || { echo "FAIL: mutation 2 was a no-op"; return 1; }
  expect_fail "mismatched restore-keys in cache-warm.yml" "$tmp/ci2.yml" "$tmp/warm2.yml" \
    "actions/cache (path, key, restore-keys) tuples differ"

  # 3. Mismatched CARGO_INCREMENTAL.
  cp "$ci_src" "$tmp/ci3.yml"
  sed 's/CARGO_INCREMENTAL: "0"/CARGO_INCREMENTAL: "1"/' "$warm_src" > "$tmp/warm3.yml"
  ! cmp -s "$warm_src" "$tmp/warm3.yml" || { echo "FAIL: mutation 3 was a no-op"; return 1; }
  expect_fail "mismatched CARGO_INCREMENTAL" "$tmp/ci3.yml" "$tmp/warm3.yml" \
    "CARGO_PROFILE_*/CARGO_INCREMENTAL env vars differ"

  # 4. Mismatched container image on a warmed job.
  cp "$ci_src" "$tmp/ci4.yml"
  awk '
    !done && /nekoterm-ci-linux@sha256:/ {
      sub(/nekoterm-ci-linux@sha256:[a-f0-9]+/, "nekoterm-ci-linux@sha256:0000000000000000000000000000000000000000000000000000000000000000")
      done = 1
    }
    { print }
  ' "$warm_src" > "$tmp/warm4.yml"
  ! cmp -s "$warm_src" "$tmp/warm4.yml" || { echo "FAIL: mutation 4 was a no-op"; return 1; }
  expect_fail "mismatched container image on warm-lint" "$tmp/ci4.yml" "$tmp/warm4.yml" \
    "container image mismatch for warm-lint"

  # 5. Mismatched job-level RUSTFLAGS on warm-lint.
  cp "$ci_src" "$tmp/ci5.yml"
  awk '
    /^  warm-lint:/ { in_wl = 1 }
    in_wl && /^    steps:/ {
      print "    env:"
      print "      RUSTFLAGS: \"-C link-arg=-fuse-ld=lld\""
      in_wl = 0
    }
    { print }
  ' "$warm_src" > "$tmp/warm5.yml"
  ! cmp -s "$warm_src" "$tmp/warm5.yml" || { echo "FAIL: mutation 5 was a no-op"; return 1; }
  expect_fail "mismatched job-level RUSTFLAGS on warm-lint" "$tmp/ci5.yml" "$tmp/warm5.yml" \
    "job-level RUSTFLAGS mismatch for warm-lint"

  # 6. hashFiles(...) path missing from on.push.paths in cache-warm.yml.
  cp "$ci_src" "$tmp/ci6.yml"
  grep -vF -- "- 'scripts/ci/xwin-sysroot.sha256'" "$warm_src" > "$tmp/warm6.yml"
  ! cmp -s "$warm_src" "$tmp/warm6.yml" || { echo "FAIL: mutation 6 was a no-op"; return 1; }
  expect_fail "hashFiles path missing from on.push.paths" "$tmp/ci6.yml" "$tmp/warm6.yml" \
    "on.push.paths missing scripts/ci/xwin-sysroot.sha256"

  return "$fail"
}

if [ "$#" -eq 2 ]; then
  check_pair "$1" "$2"
elif [ "$#" -eq 0 ]; then
  ci_real=$ROOT/.forgejo/workflows/ci.yml
  warm_real=$ROOT/.forgejo/workflows/cache-warm.yml
  check_pair "$ci_real" "$warm_real"
  run_negative_tests "$ci_real" "$warm_real"
else
  echo "usage: $0 [<ci.yml> <cache-warm.yml>]" >&2
  exit 2
fi
