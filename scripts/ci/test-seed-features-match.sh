#!/usr/bin/env bash
# Drift guard: verify crates/nekoterm/Cargo.toml and crates/nekoterm-seed/Cargo.toml
# enable the exact same `nekoterm-core` feature set (and `default-features` setting)
# so `cargo test -p nekoterm-seed` reuses compiled `nekoterm-core` artifacts without
# recompiling `nekoterm-core` with a different feature set.
#
# Usage:
#   scripts/ci/test-seed-features-match.sh                      # check repo files + run self-tests
#   scripts/ci/test-seed-features-match.sh <app.toml> <seed.toml>
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)

extract_core_dep_spec() {
  awk '
    function strip_comment(line,    i, ch, in_dq, in_sq, esc, out) {
      in_dq = 0
      in_sq = 0
      esc = 0
      out = ""
      for (i = 1; i <= length(line); i++) {
        ch = substr(line, i, 1)
        if (in_dq) {
          out = out ch
          if (esc) {
            esc = 0
          } else if (ch == "\\") {
            esc = 1
          } else if (ch == "\"") {
            in_dq = 0
          }
        } else if (in_sq) {
          out = out ch
          if (ch == "\047") {
            in_sq = 0
          }
        } else {
          if (ch == "#") {
            break
          }
          if (ch == "\"") in_dq = 1
          else if (ch == "\047") in_sq = 1
          out = out ch
        }
      }
      return out
    }
    function update_delims(text,    i, ch, in_dq, in_sq, esc) {
      in_dq = 0
      in_sq = 0
      esc = 0
      for (i = 1; i <= length(text); i++) {
        ch = substr(text, i, 1)
        if (in_dq) {
          if (esc) esc = 0
          else if (ch == "\\") esc = 1
          else if (ch == "\"") in_dq = 0
        } else if (in_sq) {
          if (ch == "\047") in_sq = 0
        } else {
          if (ch == "\"") in_dq = 1
          else if (ch == "\047") in_sq = 1
          else if (ch == "{") brace_depth++
          else if (ch == "}") brace_depth--
          else if (ch == "[") bracket_depth++
          else if (ch == "]") bracket_depth--
        }
      }
      if (brace_depth < 0) brace_depth = 0
      if (bracket_depth < 0) bracket_depth = 0
      pending_value = (text ~ /=[[:space:]]*$/) ? 1 : 0
    }
    {
      raw = $0
      sub(/\r$/, "", raw)
      line = strip_comment(raw)
      if (line ~ /^[[:space:]]*$/) next

      if (brace_depth == 0 && bracket_depth == 0 && !pending_value && line ~ /^[[:space:]]*\[[^]]+\][[:space:]]*$/) {
        in_entry = 0
        hdr = line
        sub(/^[[:space:]]*\[/, "", hdr)
        sub(/\][[:space:]]*$/, "", hdr)
        gsub(/[[:space:]]+/, "", hdr)
        if (hdr == "dependencies") {
          section = "deps"
        } else if (hdr == "dependencies.nekoterm-core" || hdr == "dependencies.\"nekoterm-core\"" || hdr == "dependencies.\047nekoterm-core\047") {
          section = "dep_core"
          found = 1
        } else {
          section = "other"
        }
        next
      }

      if (section == "dep_core") {
        buf = buf "\n" line
        update_delims(line)
        next
      }

      if (section == "deps") {
        if (in_entry) {
          buf = buf "\n" line
          update_delims(line)
          if (brace_depth == 0 && bracket_depth == 0 && !pending_value) {
            in_entry = 0
          }
          next
        }
        if (brace_depth == 0 && bracket_depth == 0 && !pending_value) {
          if (line ~ /^[[:space:]]*("nekoterm-core"|\047nekoterm-core\047|nekoterm-core)[[:space:]]*\.[[:space:]]*/) {
            found = 1
            rhs = line
            sub(/^[[:space:]]*("nekoterm-core"|\047nekoterm-core\047|nekoterm-core)[[:space:]]*\.[[:space:]]*/, "", rhs)
            buf = buf "\n" rhs
            update_delims(rhs)
            if (brace_depth > 0 || bracket_depth > 0 || pending_value) {
              in_entry = 1
            }
            next
          }
          if (line ~ /^[[:space:]]*("nekoterm-core"|\047nekoterm-core\047|nekoterm-core)[[:space:]]*=/) {
            found = 1
            rhs = line
            sub(/^[[:space:]]*("nekoterm-core"|\047nekoterm-core\047|nekoterm-core)[[:space:]]*=[[:space:]]*/, "", rhs)
            buf = buf "\n" rhs
            update_delims(line)
            if (brace_depth > 0 || bracket_depth > 0 || pending_value) {
              in_entry = 1
            }
            next
          }
        }
      }

      update_delims(line)
    }
    END {
      if (!found) {
        print "MISSING"
        exit 0
      }
      if (buf ~ /(^|[^A-Za-z0-9_-])("default-features"|\047default-features\047|default-features)[[:space:]\n]*=[[:space:]\n]*false([^A-Za-z0-9_-]|$)/) {
        print "DEFAULT_FEATURES=false"
      } else {
        print "DEFAULT_FEATURES=true"
      }
      if (match(buf, /(^|[^A-Za-z0-9_-])("features"|\047features\047|features)[[:space:]\n]*=[[:space:]\n]*\[/)) {
        rest = substr(buf, RSTART + RLENGTH)
        end_idx = index(rest, "]")
        if (end_idx > 0) {
          arr = substr(rest, 1, end_idx - 1)
          while (match(arr, /"[^"]*"|\047[^\047]*\047/)) {
            feat = substr(arr, RSTART + 1, RLENGTH - 2)
            arr = substr(arr, RSTART + RLENGTH)
            if (feat != "") {
              printf "FEATURE=%s\n", feat
            }
          }
        }
      }
    }
  ' "$1" | LC_ALL=C sort -u
}

check_pair() {
  local app_toml=$1 seed_toml=$2
  local app_spec seed_spec app_count seed_count

  [ -f "$app_toml" ] || { echo "FAIL: missing $app_toml" >&2; return 1; }
  [ -f "$seed_toml" ] || { echo "FAIL: missing $seed_toml" >&2; return 1; }

  app_spec=$(extract_core_dep_spec "$app_toml")
  seed_spec=$(extract_core_dep_spec "$seed_toml")

  if [ "$app_spec" = "MISSING" ]; then
    echo "FAIL: no [dependencies] nekoterm-core entry found in $app_toml"
    return 1
  fi
  if [ "$seed_spec" = "MISSING" ]; then
    echo "FAIL: no [dependencies] nekoterm-core entry found in $seed_toml"
    return 1
  fi

  app_count=$(printf '%s\n' "$app_spec" | grep -c '^FEATURE=' || true)
  seed_count=$(printf '%s\n' "$seed_spec" | grep -c '^FEATURE=' || true)
  if [ "$app_count" -eq 0 ]; then
    echo "FAIL: extracted 0 nekoterm-core features from $app_toml"
    return 1
  fi
  if [ "$seed_count" -eq 0 ]; then
    echo "FAIL: extracted 0 nekoterm-core features from $seed_toml"
    return 1
  fi

  if [ "$app_spec" != "$seed_spec" ]; then
    echo "FAIL: nekoterm-core dependency features differ between $app_toml and $seed_toml"
    diff -u <(printf '%s\n' "$app_spec") <(printf '%s\n' "$seed_spec") || true
    return 1
  fi

  echo "ok: nekoterm-core features match ($app_count features)"
  return 0
}

TMP_DIR=""
cleanup() {
  [ -z "$TMP_DIR" ] || rm -rf "$TMP_DIR"
}
trap cleanup EXIT

run_self_tests() {
  local app_src=$1 seed_src=$2
  local tmp fail=0
  TMP_DIR=$(mktemp -d)
  tmp=$TMP_DIR

  expect_fail() {
    local label=$1 tapp=$2 tseed=$3 want=$4
    local out rc=0
    out=$(check_pair "$tapp" "$tseed" 2>&1) || rc=$?
    if [ "$rc" -eq 0 ]; then
      echo "FAIL: negative test '$label' unexpectedly passed"
      fail=1
    elif ! printf '%s\n' "$out" | grep -qF -- "$want"; then
      echo "FAIL: negative test '$label' failed for unexpected reason (expected '$want'):"
      printf '%s\n' "$out"
      fail=1
    else
      echo "ok: negative test '$label' failed as expected"
    fi
  }

  expect_pass() {
    local label=$1 tapp=$2 tseed=$3
    local out rc=0
    out=$(check_pair "$tapp" "$tseed" 2>&1) || rc=$?
    if [ "$rc" -ne 0 ]; then
      echo "FAIL: positive test '$label' unexpectedly failed:"
      printf '%s\n' "$out"
      fail=1
    else
      echo "ok: positive test '$label' passed as expected"
    fi
  }

  # 1. Missing feature in nekoterm-seed/Cargo.toml.
  sed 's/, "mcp"//' "$seed_src" > "$tmp/seed_missing.toml"
  ! cmp -s "$seed_src" "$tmp/seed_missing.toml" || { echo "FAIL: mutation 1 was a no-op"; return 1; }
  expect_fail "missing feature in seed" "$app_src" "$tmp/seed_missing.toml" \
    "nekoterm-core dependency features differ"

  # 2. Extra feature in nekoterm-seed/Cargo.toml.
  sed 's/"mcp"/"mcp", "extra-feature"/' "$seed_src" > "$tmp/seed_extra.toml"
  ! cmp -s "$seed_src" "$tmp/seed_extra.toml" || { echo "FAIL: mutation 2 was a no-op"; return 1; }
  expect_fail "extra feature in seed" "$app_src" "$tmp/seed_extra.toml" \
    "nekoterm-core dependency features differ"

  # 3. Mismatched default-features in nekoterm-seed/Cargo.toml.
  sed 's/default-features = false/default-features = true/' "$seed_src" > "$tmp/seed_df.toml"
  ! cmp -s "$seed_src" "$tmp/seed_df.toml" || { echo "FAIL: mutation 3 was a no-op"; return 1; }
  expect_fail "mismatched default-features in seed" "$app_src" "$tmp/seed_df.toml" \
    "nekoterm-core dependency features differ"

  # 4. Missing nekoterm-core dependency in seed.
  cat > "$tmp/seed_nodep.toml" <<'EOF'
[package]
name = "nekoterm-seed"
version = "0.1.0"

[dependencies]
serde_json = "1"
EOF
  expect_fail "missing nekoterm-core dep in seed" "$app_src" "$tmp/seed_nodep.toml" \
    "no [dependencies] nekoterm-core entry found"

  # 5. Reordered features with same set should pass.
  cat > "$tmp/app_order.toml" <<'EOF'
[dependencies]
nekoterm-core = { path = "../nekoterm-core", default-features = false, features = ["ssh", "telnet", "mcp"] }
EOF
  cat > "$tmp/seed_order.toml" <<'EOF'
[dependencies]
nekoterm-core = { path = "../nekoterm-core", default-features = false, features = ["mcp", "ssh", "telnet"] }
EOF
  expect_pass "reordered feature set matches" "$tmp/app_order.toml" "$tmp/seed_order.toml"

  # 6. Multi-line [dependencies.nekoterm-core] table matches inline form.
  cat > "$tmp/seed_table.toml" <<'EOF'
[dependencies.nekoterm-core]
path = "../nekoterm-core"
default-features = false
features = [
  "telnet", # comment ignored
  "mcp",
  "ssh",
]
EOF
  expect_pass "multi-line table form matches inline form" "$tmp/app_order.toml" "$tmp/seed_table.toml"

  # 7. Standalone [...] line after `features =` across a newline in [dependencies.nekoterm-core].
  cat > "$tmp/seed_table_nl.toml" <<'EOF'
[dependencies.nekoterm-core]
path = "../nekoterm-core"
default-features = false
features =
  ["ssh", "telnet", "mcp"]
EOF
  expect_pass "multiline features = newline [...] in table" "$tmp/app_order.toml" "$tmp/seed_table_nl.toml"

  # 8. Standalone [...] line after `features =` inside a multiline inline table.
  cat > "$tmp/seed_inline_nl.toml" <<'EOF'
[dependencies]
"nekoterm-core" = {
  path = "../nekoterm-core",
  default-features = false,
  features =
    ["mcp", "ssh", "telnet"]
}
EOF
  expect_pass "quoted key multiline inline table with newline [...]" "$tmp/app_order.toml" "$tmp/seed_inline_nl.toml"

  # 9. Dotted keys under [dependencies] with multiline array.
  cat > "$tmp/seed_dotted.toml" <<'EOF'
[dependencies]
nekoterm-core.path = "../nekoterm-core"
nekoterm-core.default-features = false
nekoterm-core.features =
  ["telnet", "mcp", "ssh"]
EOF
  expect_pass "dotted keys with multiline array" "$tmp/app_order.toml" "$tmp/seed_dotted.toml"

  # 10. Negative test: multiline features = newline [...] missing a feature fails.
  cat > "$tmp/seed_table_nl_bad.toml" <<'EOF'
[dependencies.nekoterm-core]
path = "../nekoterm-core"
default-features = false
features =
  ["ssh", "telnet"]
EOF
  expect_fail "multiline features = newline [...] missing feature" "$tmp/app_order.toml" "$tmp/seed_table_nl_bad.toml" \
    "nekoterm-core dependency features differ"

  return "$fail"
}

if [ "$#" -eq 2 ]; then
  check_pair "$1" "$2"
elif [ "$#" -eq 0 ]; then
  app_real=$ROOT/crates/nekoterm/Cargo.toml
  seed_real=$ROOT/crates/nekoterm-seed/Cargo.toml
  check_pair "$app_real" "$seed_real"
  run_self_tests "$app_real" "$seed_real"
else
  echo "usage: $0 [<app-Cargo.toml> <seed-Cargo.toml>]" >&2
  exit 2
fi
