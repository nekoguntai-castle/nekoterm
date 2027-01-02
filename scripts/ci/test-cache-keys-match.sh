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
        if (raw ~ /actions\/cache(\/restore)?@/) {
          in_cache = 1
        }
        next
      }
      if (raw ~ /^[[:space:]]*uses:[[:space:]]*.*actions\/cache(\/restore)?@/) {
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
  ' "$1" | LC_ALL=C sort -u
}

extract_cargo_env() {
  awk '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    /^env:/ { in_env = 1; next }
    /^[^[:space:]#]/ { in_env = 0 }
    in_env && /^[[:space:]]+(CARGO_PROFILE_[A-Za-z0-9_]+|CARGO_INCREMENTAL|NEKOTERM_GIT_COMMIT):/ {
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
      if (attr == "test_profile" && in_env && raw ~ /^      NEKOTERM_TEST_PROFILE:[[:space:]]*/) {
        sub(/^      NEKOTERM_TEST_PROFILE:[[:space:]]*/, "", raw)
        sub(/[[:space:]]+$/, "", raw)
        print raw
        exit
      }
      if (attr == "docker_profile" && in_env && raw ~ /^      NEKOTERM_DOCKER_PROFILE:[[:space:]]*/) {
        sub(/^      NEKOTERM_DOCKER_PROFILE:[[:space:]]*/, "", raw)
        sub(/[[:space:]]+$/, "", raw)
        print raw
        exit
      }
    }
  ' "$file"
}

extract_job_build_env_cmd() {
  local file=$1 job=$2
  awk -v job="$job" '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    raw ~ /^jobs:/ { in_jobs = 1; next }
    in_jobs && raw ~ /^[^[:space:]#]/ { in_jobs = 0; in_job = 0 }
    in_jobs && raw ~ /^  [A-Za-z0-9_-]+:/ {
      name = raw
      sub(/^  /, "", name)
      sub(/:.*/, "", name)
      in_job = (name == job)
      in_steps = 0
      next
    }
    in_job && raw ~ /^    steps:/ { in_steps = 1; next }
    in_job && raw ~ /^    [A-Za-z0-9_-]+:/ && raw !~ /^    steps:/ { in_steps = 0; next }
    in_job && in_steps && raw ~ /setup-ci-build-env\.sh/ && raw !~ /^[[:space:]]*#/ && raw !~ /^[[:space:]]*(-[[:space:]]+)?name:[[:space:]]*/ {
      line = raw
      sub(/[[:space:]]*#.*$/, "", line)
      sub(/^[[:space:]]*(run:[[:space:]]*)?(bash[[:space:]]+)?/, "", line)
      sub(/[[:space:]]+$/, "", line)
      if (line != "") print line
    }
  ' "$file"
}

extract_job_sccache_env() {
  local file=$1 job=$2
  awk -v job="$job" '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    raw ~ /^jobs:/ { in_jobs = 1; next }
    in_jobs && raw ~ /^[^[:space:]#]/ { in_jobs = 0; in_job = 0; in_steps = 0; in_cfg_step = 0; in_step_env = 0 }
    in_jobs && raw ~ /^  [A-Za-z0-9_-]+:/ {
      name = raw
      sub(/^  /, "", name)
      sub(/:.*/, "", name)
      in_job = (name == job)
      in_steps = 0
      in_cfg_step = 0
      in_step_env = 0
      next
    }
    in_job && raw ~ /^    steps:/ { in_steps = 1; in_cfg_step = 0; in_step_env = 0; next }
    in_job && raw ~ /^    [A-Za-z0-9_-]+:/ && raw !~ /^    steps:/ { in_steps = 0; in_cfg_step = 0; in_step_env = 0; next }
    in_job && in_steps {
      if (raw ~ /^[[:space:]]*$/ || raw ~ /^[[:space:]]*#/) {
        next
      }
      if (raw ~ /^      -[[:space:]]+/) {
        in_step_env = 0
        t = raw
        sub(/^      -[[:space:]]+/, "", t)
        sub(/[[:space:]]*#.*$/, "", t)
        sub(/[[:space:]]+$/, "", t)
        in_cfg_step = (t == "name: Configure CI build environment")
        next
      }
      if (!in_cfg_step) {
        next
      }
      if (raw ~ /^        env:[[:space:]]*(#.*)?$/) {
        in_step_env = 1
        next
      }
      if (raw ~ /^        [A-Za-z0-9_-]+:/) {
        in_step_env = 0
        next
      }
      if (in_step_env && raw ~ /^          SCCACHE_WEBDAV_[A-Za-z0-9_]+:[[:space:]]*/) {
        line = raw
        sub(/^          /, "", line)
        sub(/[[:space:]]*#.*$/, "", line)
        sub(/[[:space:]]+$/, "", line)
        print line
      }
    }
  ' "$file" | LC_ALL=C sort
}

extract_push_branches() {
  awk '
    {
      raw = $0
      sub(/\r$/, "", raw)
    }
    raw ~ /^on:/ { in_on = 1; in_push = 0; in_branches = 0; next }
    in_on && raw ~ /^[^[:space:]#]/ { in_on = 0; in_push = 0; in_branches = 0 }
    in_on && raw ~ /^  push:/ { in_push = 1; in_branches = 0; next }
    in_on && raw ~ /^  [A-Za-z0-9_-]+:/ && raw !~ /^  push:/ { in_push = 0; in_branches = 0 }
    in_push && raw ~ /^    branches:[[:space:]]*\[/ {
      val = raw
      sub(/^    branches:[[:space:]]*\[/, "", val)
      sub(/\][[:space:]]*(#.*)?$/, "", val)
      n = split(val, parts, ",")
      for (i = 1; i <= n; i++) {
        b = parts[i]
        sub(/^[[:space:]]+/, "", b)
        sub(/[[:space:]]+$/, "", b)
        gsub(/^["'\'']|["'\'']$/, "", b)
        if (b != "") print b
      }
      next
    }
    in_push && raw ~ /^    branches:[[:space:]]*(#.*)?$/ { in_branches = 1; next }
    in_push && raw ~ /^    [A-Za-z0-9_-]+:/ && raw !~ /^    branches:/ { in_branches = 0 }
    in_branches && raw ~ /^      -[[:space:]]+/ {
      b = raw
      sub(/^      -[[:space:]]+/, "", b)
      sub(/[[:space:]]*#.*$/, "", b)
      sub(/[[:space:]]*$/, "", b)
      gsub(/^["'\'']|["'\'']$/, "", b)
      if (b != "") print b
    }
  ' "$1" | LC_ALL=C sort -u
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

extract_save_guard_issues() {
  awk '
    function trim(s) {
      sub(/^[[:space:]]+/, "", s)
      sub(/[[:space:]]+$/, "", s)
      return s
    }
    function append_val(cur, item, sep) {
      return (cur == "") ? item : (cur sep item)
    }
    function handle_kv(k, v, ind) {
      if (k == "name") {
        step_name = v
      } else if (k == "id") {
        step_id = v
      } else if (k == "uses") {
        if (v ~ /actions\/cache\/restore@/) step_kind = "restore"
        else if (v ~ /actions\/cache\/save@/) step_kind = "save"
      } else if (k == "if") {
        if (v == "|" || v == ">" || v == "|-" || v == ">-") {
          field = "if"
          field_indent = ind
        } else {
          if_val = v
        }
      } else if (k == "path") {
        if (v == "|" || v == ">" || v == "|-" || v == ">-") {
          field = "path"
          field_indent = ind
        } else {
          path_val = v
        }
      } else if (k == "key") {
        if (v == "|" || v == ">" || v == "|-" || v == ">-") {
          field = "key"
          field_indent = ind
        } else {
          key_val = v
        }
      } else if (v == "|" || v == ">" || v == "|-" || v == ">-") {
        field = "other"
        field_indent = ind
      }
    }
    function flush_step() {
      if (step_kind == "restore" && step_id != "") {
        restore_paths[step_id] = path_val
      } else if (step_kind == "save") {
        save_count++
        job_saves++
        save_names[job_saves] = step_name
        save_ifs[job_saves] = if_val
        save_paths[job_saves] = path_val
        save_keys[job_saves] = key_val
        save_lines[job_saves] = step_line
      }
      step_name = ""
      step_id = ""
      step_kind = ""
      if_val = ""
      path_val = ""
      key_val = ""
      field = ""
      field_indent = -1
    }
    function flush_job(    i, label, ref_id, hit_pat) {
      flush_step()
      for (i = 1; i <= job_saves; i++) {
        label = cur_job ":" (save_names[i] != "" ? save_names[i] : ("line " save_lines[i]))
        if (save_ifs[i] !~ /!startsWith\(github\.ref,[[:space:]]*'\''refs\/heads\/forgejo-mq\/'\''\)/) {
          printf "ISSUE:actions/cache/save step missing forgejo-mq guard: %s\n", label
        }
        ref_id = save_keys[i]
        gsub(/^["'\'']|["'\'']$/, "", ref_id)
        if (ref_id !~ /^\$\{\{[[:space:]]*steps\.[A-Za-z0-9_-]+\.outputs\.cache-primary-key[[:space:]]*\}\}$/) {
          printf "ISSUE:actions/cache/save step missing steps.<id>.outputs.cache-primary-key key: %s\n", label
        } else {
          sub(/^\$\{\{[[:space:]]*steps\./, "", ref_id)
          sub(/\.outputs\.cache-primary-key[[:space:]]*\}\}$/, "", ref_id)
          if (!(ref_id in restore_paths)) {
            printf "ISSUE:actions/cache/save step references unknown restore id '\''%s'\'' in same job: %s\n", ref_id, label
          } else {
            if (save_paths[i] == "" || save_paths[i] != restore_paths[ref_id]) {
              printf "ISSUE:actions/cache/save path mismatch vs restore '\''%s'\'' (%s vs %s): %s\n", ref_id, save_paths[i], restore_paths[ref_id], label
            }
            hit_pat = "steps\\." ref_id "\\.outputs\\.cache-hit[[:space:]]*!=[[:space:]]*('\''true'\''|\"true\")"
            if (save_ifs[i] !~ hit_pat) {
              printf "ISSUE:actions/cache/save step missing cache-hit guard for '\''%s'\'': %s\n", ref_id, label
            }
          }
        }
      }
      delete restore_paths
      delete save_names
      delete save_ifs
      delete save_paths
      delete save_keys
      delete save_lines
      job_saves = 0
      step_indent = -1
      in_steps = 0
    }
    {
      raw = $0
      sub(/\r$/, "", raw)
      if (raw ~ /^[[:space:]]*$/ || raw ~ /^[[:space:]]*#/) {
        next
      }
      if (raw ~ /^jobs:[[:space:]]*$/) {
        in_jobs = 1
        next
      }
      if (!in_jobs) {
        next
      }
      if (raw ~ /^[^[:space:]]/) {
        flush_job()
        in_jobs = 0
        cur_job = ""
        next
      }
      if (raw ~ /^  [A-Za-z0-9_-]+:/) {
        flush_job()
        cur_job = raw
        sub(/^  /, "", cur_job)
        sub(/:.*/, "", cur_job)
        next
      }
      if (cur_job == "") {
        next
      }
      if (raw ~ /^    steps:[[:space:]]*$/) {
        in_steps = 1
        step_indent = -1
        next
      }
      if (raw ~ /^    [A-Za-z0-9_-]+:/) {
        flush_step()
        in_steps = 0
        step_indent = -1
        next
      }
      if (!in_steps) {
        next
      }
      match(raw, /[^ ]/)
      indent = RSTART - 1
      t = trim(raw)
      if (field != "" && indent > field_indent) {
        if (field == "if") if_val = append_val(if_val, t, " ")
        else if (field == "path") path_val = append_val(path_val, t, ",")
        else if (field == "key") key_val = append_val(key_val, t, ",")
        next
      }
      field = ""
      field_indent = -1
      if (raw ~ /^[[:space:]]*-[[:space:]]+/ && (step_indent < 0 || indent == step_indent)) {
        flush_step()
        if (step_indent < 0) step_indent = indent
        step_line = NR
        t = raw
        sub(/^[[:space:]]*-[[:space:]]+/, "", t)
        t = trim(t)
        if (t ~ /^[A-Za-z0-9_-]+:[[:space:]]*/) {
          k = t; sub(/:.*/, "", k)
          v = t; sub(/^[A-Za-z0-9_-]+:[[:space:]]*/, "", v); v = trim(v)
          handle_kv(k, v, indent)
        }
        next
      }
      if (t ~ /^[A-Za-z0-9_-]+:[[:space:]]*/) {
        k = t; sub(/:.*/, "", k)
        v = t; sub(/^[A-Za-z0-9_-]+:[[:space:]]*/, "", v); v = trim(v)
        handle_kv(k, v, indent)
      }
    }
    END {
      flush_job()
      printf "COUNT:%d\n", save_count
    }
  ' "$1"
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

  # b. Top-level CARGO_PROFILE_*, CARGO_INCREMENTAL, and NEKOTERM_GIT_COMMIT env vars.
  local ci_env warm_env
  ci_env=$(extract_cargo_env "$ci_yml")
  warm_env=$(extract_cargo_env "$warm_yml")

  if [ -z "$ci_env" ]; then
    echo "FAIL: extracted 0 CARGO_PROFILE_*/CARGO_INCREMENTAL/NEKOTERM_GIT_COMMIT env vars from $ci_yml"
    fail=1
  elif [ "$ci_env" != "$warm_env" ]; then
    echo "FAIL: CARGO_PROFILE_*/CARGO_INCREMENTAL env vars differ between $ci_yml and $warm_yml"
    diff -u <(printf '%s\n' "$ci_env") <(printf '%s\n' "$warm_env") || true
    fail=1
  else
    echo "ok: CARGO_PROFILE_*, CARGO_INCREMENTAL, and NEKOTERM_GIT_COMMIT match"
  fi

  # c & d. Container images, job-level RUSTFLAGS, and NEKOTERM_{TEST,DOCKER}_PROFILE for every warmed job pair.
  local pair warm_job ci_job ci_img warm_img ci_rf warm_rf ci_tp warm_tp ci_dp warm_dp
  for pair in \
    "warm-lint:lint" \
    "warm-build:build" \
    "warm-test:test" \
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

    ci_tp=$(extract_job_attr "$ci_yml" "$ci_job" test_profile)
    warm_tp=$(extract_job_attr "$warm_yml" "$warm_job" test_profile)
    if [ "$ci_tp" != "$warm_tp" ]; then
      echo "FAIL: job-level NEKOTERM_TEST_PROFILE mismatch for $warm_job ($warm_tp) vs $ci_job ($ci_tp)"
      fail=1
    else
      echo "ok: job-level NEKOTERM_TEST_PROFILE matches for $warm_job <-> $ci_job"
    fi

    ci_dp=$(extract_job_attr "$ci_yml" "$ci_job" docker_profile)
    warm_dp=$(extract_job_attr "$warm_yml" "$warm_job" docker_profile)
    if [ "$ci_dp" != "$warm_dp" ]; then
      echo "FAIL: job-level NEKOTERM_DOCKER_PROFILE mismatch for $warm_job ($warm_dp) vs $ci_job ($ci_dp)"
      fail=1
    else
      echo "ok: job-level NEKOTERM_DOCKER_PROFILE matches for $warm_job <-> $ci_job"
    fi
  done

  # e. Every dependency/toolchain/CI-infra literal path inside hashFiles(...) in cache-warm.yml
  #    and cache-warm.yml itself must be covered by on.push.paths in cache-warm.yml; crates/*/src/**
  #    is intentionally excluded because WebDAV sccache warms Rust source edits on PR/MQ runs.
  local push_paths hash_paths p covered checked=0
  push_paths=$(extract_push_paths "$warm_yml")
  hash_paths=$(extract_hashfiles_paths "$warm_yml")

  if [ -z "$hash_paths" ]; then
    echo "FAIL: extracted 0 hashFiles(...) paths from $warm_yml"
    fail=1
  else
    while IFS= read -r p; do
      [ -n "$p" ] || continue
      if [[ "$p" =~ ^crates/[^/]+/src/ ]]; then
        continue
      fi
      checked=$((checked + 1))
      covered=0
      if printf '%s\n' "$push_paths" | grep -qxF "$p"; then
        covered=1
      elif [[ "$p" == third_party/* ]] && printf '%s\n' "$push_paths" | grep -qxF "third_party/**"; then
        covered=1
      elif [[ "$p" =~ ^crates/[^/]+/Cargo\.toml$ ]] && printf '%s\n' "$push_paths" | grep -qxF "crates/*/Cargo.toml"; then
        covered=1
      elif [[ "$p" == scripts/ci/* ]] && printf '%s\n' "$push_paths" | grep -qxF "scripts/ci/**"; then
        covered=1
      fi
      if [ "$covered" -eq 1 ]; then
        echo "ok: on.push.paths covers $p"
      else
        echo "FAIL: $warm_yml on.push.paths missing $p"
        fail=1
      fi
    done < <(printf '%s\n.forgejo/workflows/cache-warm.yml\n' "$hash_paths" | LC_ALL=C sort -u)
    [ "$checked" -gt 0 ] || { echo "FAIL: checked 0 push paths"; fail=1; }
  fi

  if printf '%s\n' "$push_paths" | grep -qE '^crates/(\*|[^/]+)/src/'; then
    echo "FAIL: $warm_yml on.push.paths should not trigger on ordinary Rust source paths (crates/*/src/**)"
    fail=1
  else
    echo "ok: $warm_yml on.push.paths excludes ordinary Rust source edits"
  fi

  # f. Every actions/cache/save step in ci.yml must pair with a same-job restore step,
  #    match its path:, and guard against both refs/heads/forgejo-mq/ and cache-hit == 'true'.
  local save_out save_count=0 save_bad=0 line
  save_out=$(extract_save_guard_issues "$ci_yml")
  while IFS= read -r line; do
    case "$line" in
      COUNT:*) save_count=${line#COUNT:} ;;
      ISSUE:*)
        echo "FAIL: ${line#ISSUE:}"
        save_bad=1
        fail=1
        ;;
    esac
  done <<< "$save_out"
  if [ "$save_count" -eq 0 ]; then
    echo "FAIL: extracted 0 actions/cache/save steps from $ci_yml"
    fail=1
  elif [ "$save_bad" -eq 0 ]; then
    echo "ok: all $save_count actions/cache/save steps pair with same-job restore and guard forgejo-mq/* + cache-hit"
  fi

  # g. setup-ci-build-env.sh invocation and SCCACHE_WEBDAV_* env vars stay in sync across all build pairs.
  local ci_be warm_be ci_sc warm_sc
  for pair in \
    "warm-lint:lint" \
    "warm-build:build" \
    "warm-test:test" \
    "warm-docker:docker" \
    "warm-cross-windows:cross-windows"
  do
    warm_job=${pair%%:*}
    ci_job=${pair#*:}

    ci_be=$(extract_job_build_env_cmd "$ci_yml" "$ci_job")
    warm_be=$(extract_job_build_env_cmd "$warm_yml" "$warm_job")
    if [ -z "$ci_be" ] || [ -z "$warm_be" ] || [ "$ci_be" != "$warm_be" ]; then
      echo "FAIL: setup-ci-build-env.sh mismatch for $warm_job ($warm_be) vs $ci_job ($ci_be)"
      fail=1
    else
      echo "ok: setup-ci-build-env.sh matches for $warm_job <-> $ci_job"
    fi

    ci_sc=$(extract_job_sccache_env "$ci_yml" "$ci_job")
    warm_sc=$(extract_job_sccache_env "$warm_yml" "$warm_job")
    if [ -z "$ci_sc" ] || [ -z "$warm_sc" ] || [ "$ci_sc" != "$warm_sc" ]; then
      echo "FAIL: SCCACHE_WEBDAV_* env mismatch for $warm_job vs $ci_job"
      diff -u <(printf '%s\n' "$ci_sc") <(printf '%s\n' "$warm_sc") || true
      fail=1
    else
      echo "ok: SCCACHE_WEBDAV_* env matches for $warm_job <-> $ci_job"
    fi
  done

  # h. ci.yml on.push.branches must include 'forgejo-mq/**' so batched merge-queue branches trigger CI.
  local ci_branches
  ci_branches=$(extract_push_branches "$ci_yml")
  if printf '%s\n' "$ci_branches" | grep -qxF "forgejo-mq/**"; then
    echo "ok: $ci_yml on.push.branches includes forgejo-mq/**"
  else
    echo "FAIL: $ci_yml on.push.branches missing 'forgejo-mq/**' (found: $(printf '%s' "$ci_branches" | tr '\n' ' '))"
    fail=1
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
  awk '
    !done && /trixie-lint-v[0-9]+-\r?$/ {
      sub(/trixie-lint-v[0-9]+-/, "trixie-lint-v99-")
      done = 1
    }
    { print }
  ' "$warm_src" > "$tmp/warm2.yml"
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

  # 7. actions/cache/save step in ci.yml missing forgejo-mq/* guard.
  awk '
    /^      - name: Save cargo and target cache/ { in_save = 1 }
    in_save && !done && /!startsWith\(github\.ref,[[:space:]]*'\''refs\/heads\/forgejo-mq\/'\''\)[[:space:]]*&&[[:space:]]*/ {
      sub(/!startsWith\(github\.ref,[[:space:]]*'\''refs\/heads\/forgejo-mq\/'\''\)[[:space:]]*&&[[:space:]]*/, "")
      done = 1
      in_save = 0
    }
    { print }
  ' "$ci_src" > "$tmp/ci7.yml"
  cp "$warm_src" "$tmp/warm7.yml"
  ! cmp -s "$ci_src" "$tmp/ci7.yml" || { echo "FAIL: mutation 7 was a no-op"; return 1; }
  expect_fail "actions/cache/save missing forgejo-mq guard" "$tmp/ci7.yml" "$tmp/warm7.yml" \
    "actions/cache/save step missing forgejo-mq guard"

  # 8. actions/cache/save step in ci.yml missing cache-hit != 'true' guard.
  awk '
    /^      - name: Save cargo and target cache/ { in_save = 1 }
    in_save && !done && /[[:space:]]*&&[[:space:]]*steps\.[A-Za-z0-9_-]+\.outputs\.cache-hit[[:space:]]*!=[[:space:]]*'\''true'\''/ {
      sub(/[[:space:]]*&&[[:space:]]*steps\.[A-Za-z0-9_-]+\.outputs\.cache-hit[[:space:]]*!=[[:space:]]*'\''true'\''/, "")
      done = 1
      in_save = 0
    }
    { print }
  ' "$ci_src" > "$tmp/ci8.yml"
  cp "$warm_src" "$tmp/warm8.yml"
  ! cmp -s "$ci_src" "$tmp/ci8.yml" || { echo "FAIL: mutation 8 was a no-op"; return 1; }
  expect_fail "actions/cache/save missing cache-hit guard" "$tmp/ci8.yml" "$tmp/warm8.yml" \
    "actions/cache/save step missing cache-hit guard"

  # 9. actions/cache/save step with mismatched path: vs its paired restore step.
  awk '
    /^      - name: Save cargo and target cache/ { in_save = 1 }
    in_save && !done && /^[[:space:]]+target[[:space:]]*$/ {
      sub(/target/, "target-mismatch")
      done = 1
      in_save = 0
    }
    { print }
  ' "$ci_src" > "$tmp/ci9.yml"
  cp "$warm_src" "$tmp/warm9.yml"
  ! cmp -s "$ci_src" "$tmp/ci9.yml" || { echo "FAIL: mutation 9 was a no-op"; return 1; }
  expect_fail "actions/cache/save mismatched path vs restore" "$tmp/ci9.yml" "$tmp/warm9.yml" \
    "actions/cache/save path mismatch"

  # 10. Mismatched job-level NEKOTERM_TEST_PROFILE on warm-test.
  cp "$ci_src" "$tmp/ci10.yml"
  awk '
    /^  warm-test:/ { in_wt = 1 }
    in_wt && !done && /NEKOTERM_TEST_PROFILE:[[:space:]]*ci-unit/ {
      sub(/ci-unit/, "ci-test")
      done = 1
      in_wt = 0
    }
    { print }
  ' "$warm_src" > "$tmp/warm10.yml"
  ! cmp -s "$warm_src" "$tmp/warm10.yml" || { echo "FAIL: mutation 10 was a no-op"; return 1; }
  expect_fail "mismatched job-level NEKOTERM_TEST_PROFILE on warm-test" "$tmp/ci10.yml" "$tmp/warm10.yml" \
    "job-level NEKOTERM_TEST_PROFILE mismatch for warm-test"

  # 11. Mismatched setup-ci-build-env.sh flag on warm-build.
  cp "$ci_src" "$tmp/ci11.yml"
  awk '
    /^  warm-build:/ { in_wb = 1 }
    in_wb && !done && /setup-ci-build-env\.sh --linker=fast/ {
      sub(/--linker=fast/, "--linker=none")
      done = 1
      in_wb = 0
    }
    { print }
  ' "$warm_src" > "$tmp/warm11.yml"
  ! cmp -s "$warm_src" "$tmp/warm11.yml" || { echo "FAIL: mutation 11 was a no-op"; return 1; }
  expect_fail "mismatched setup-ci-build-env.sh flag on warm-build" "$tmp/ci11.yml" "$tmp/warm11.yml" \
    "setup-ci-build-env.sh mismatch for warm-build"

  # 12. Missing SCCACHE_WEBDAV_ENDPOINT on warm-build.
  cp "$ci_src" "$tmp/ci12.yml"
  awk '
    /^  warm-build:/ { in_wb = 1 }
    in_wb && !done && /SCCACHE_WEBDAV_ENDPOINT:/ {
      done = 1
      in_wb = 0
      next
    }
    { print }
  ' "$warm_src" > "$tmp/warm12.yml"
  ! cmp -s "$warm_src" "$tmp/warm12.yml" || { echo "FAIL: mutation 12 was a no-op"; return 1; }
  expect_fail "missing SCCACHE_WEBDAV_ENDPOINT on warm-build" "$tmp/ci12.yml" "$tmp/warm12.yml" \
    "SCCACHE_WEBDAV_* env mismatch for warm-build"

  # 13. ci.yml on.push.branches regressed from forgejo-mq/** to forgejo-mq/*.
  sed "s|forgejo-mq/\*\*|forgejo-mq/*|" "$ci_src" > "$tmp/ci13.yml"
  cp "$warm_src" "$tmp/warm13.yml"
  ! cmp -s "$ci_src" "$tmp/ci13.yml" || { echo "FAIL: mutation 13 was a no-op"; return 1; }
  expect_fail "ci.yml on.push.branches regressed to single-star forgejo-mq/*" "$tmp/ci13.yml" "$tmp/warm13.yml" \
    "on.push.branches missing 'forgejo-mq/**'"

  # 14. Mismatched NEKOTERM_GIT_COMMIT.
  cp "$ci_src" "$tmp/ci14.yml"
  sed 's/NEKOTERM_GIT_COMMIT: "000000000000"/NEKOTERM_GIT_COMMIT: "111111111111"/' "$warm_src" > "$tmp/warm14.yml"
  ! cmp -s "$warm_src" "$tmp/warm14.yml" || { echo "FAIL: mutation 14 was a no-op"; return 1; }
  expect_fail "mismatched NEKOTERM_GIT_COMMIT" "$tmp/ci14.yml" "$tmp/warm14.yml" \
    "CARGO_PROFILE_*/CARGO_INCREMENTAL env vars differ"

  # 15. Mismatched NEKOTERM_DOCKER_PROFILE on warm-docker.
  cp "$ci_src" "$tmp/ci15.yml"
  awk '
    /^  warm-docker:/ { in_wd = 1 }
    in_wd && !done && /NEKOTERM_DOCKER_PROFILE:[[:space:]]*ci-test/ {
      sub(/ci-test/, "release")
      done = 1
      in_wd = 0
    }
    { print }
  ' "$warm_src" > "$tmp/warm15.yml"
  ! cmp -s "$warm_src" "$tmp/warm15.yml" || { echo "FAIL: mutation 15 was a no-op"; return 1; }
  expect_fail "mismatched job-level NEKOTERM_DOCKER_PROFILE on warm-docker" "$tmp/ci15.yml" "$tmp/warm15.yml" \
    "job-level NEKOTERM_DOCKER_PROFILE mismatch for warm-docker"

  # 16. Ordinary Rust source path added back to cache-warm.yml on.push.paths.
  cp "$ci_src" "$tmp/ci16.yml"
  awk '
    /^    paths:/ { print; print "      - '\''crates/nekoterm-core/src/**'\''"; next }
    { print }
  ' "$warm_src" > "$tmp/warm16.yml"
  ! cmp -s "$warm_src" "$tmp/warm16.yml" || { echo "FAIL: mutation 16 was a no-op"; return 1; }
  expect_fail "Rust source path in cache-warm.yml on.push.paths" "$tmp/ci16.yml" "$tmp/warm16.yml" \
    "on.push.paths should not trigger on ordinary Rust source paths"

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
