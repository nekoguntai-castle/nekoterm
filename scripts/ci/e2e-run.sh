#!/usr/bin/env bash
# Run the end-to-end scripts (scripts/e2e*.sh) of one CI group and fail the job if any of them fails.
#
#   scripts/ci/e2e-run.sh GROUP      run every script listed for GROUP in scripts/ci/e2e-groups.txt
#   scripts/ci/e2e-run.sh check      only verify that the group list and scripts/e2e*.sh agree
#   scripts/ci/e2e-run.sh cleanup    remove this run's fixture containers and volumes
#
# The binary and the test binary must be built before (cargo build --release -p nekoterm and
# cargo test --release -p nekoterm-seed --lib --no-run), so no script's time goes into compiling.
#
# A script counts as passed only if ALL of these hold:
#   - it exits 0 within E2E_SCRIPT_TIMEOUT seconds (default 1500);
#   - it printed at least one passing check ("ok:" or "PASS" at the start of a line): a script that
#     prints nothing and exits 0 is a failure;
#   - it printed no line starting with FAIL;
#   - it printed no line starting with "skip" (a check that did not run must not look like a pass),
#     except the ones listed as "allow-skip" in e2e-groups.txt.
# Every script of the group runs even after one failed; the exit status is non-zero if any did.
#
# Set E2E_JOBS (default 1) to run up to that many scripts concurrently within the group. When > 1,
# each script gets its own worker slot fixture id (worker_fixture_id) and disjoint Xvfb display
# (NEKOTERM_E2E_DISPLAY), fixture images are pre-built or pulled once before launching workers,
# and each script's grouped output is printed once it finishes.
#
# With E2E_FIXTURES=1 (docker-socket runners) the fixtures use scripts/ci/docker-publish-all.sh as
# their container runtime (ports on the host, forwarded to the job's 127.0.0.1) and carry the run's
# id (scripts/ci/fixture-id.sh; the workflow sets NEKOTERM_CI_MATRIX to the group so concurrent
# groups of one run differ). Before and after every script the script's fixtures are removed, also
# when the job fails or is interrupted. Output goes to target/e2e-out/<script>/ (screenshots,
# app.log) and target/e2e-out/<script>.log; files over 5 MB are deleted afterwards so the artifact
# stays small.
set -uo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
GROUPS_FILE=${E2E_GROUPS_FILE:-$ROOT/scripts/ci/e2e-groups.txt}
WORKFLOW=${E2E_WORKFLOW:-$ROOT/.forgejo/workflows/ci.yml}
OUTROOT=$ROOT/target/e2e-out
SSH_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh
TELNET_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh
RESILIENT_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/resilient-fixture.sh
RD_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/rd-fixture.sh

# entries GROUP SCRIPT [REASON...] without comments and blank lines
all_lines() { sed -e 's/#.*//' -e '/^[[:space:]]*$/d' "$GROUPS_FILE"; }
entries() { all_lines | awk '$1 != "allow-skip" && $1 != "drop-dac"'; }
# drop-dac lines: "drop-dac <script>": the script tests a refused write (a read-only folder). Root ignores
# file modes (CAP_DAC_OVERRIDE), so as root it runs without that capability and the modes apply.
wants_drop_dac() { all_lines | awk -v n="$1" '$1 == "drop-dac" && $2 == n' | grep -q .; }
# allow-skip lines: "allow-skip <script> <text>": a skip line of that script that contains <text>
# is expected (the tool it needs is not available in CI) and does not fail the script.
allowed_skips() { all_lines | awk -v n="$1" '$1 == "allow-skip" && $2 == n { $1 = ""; $2 = ""; sub(/^ +/, ""); print }'; }

check_list() {
  local bad=0 f n g s c
  for f in "$ROOT"/scripts/e2e*.sh; do
    n=$(basename "$f")
    c=$(entries | awk -v n="$n" '$2 == n' | wc -l)
    if [ "$c" -ne 1 ]; then
      echo "e2e-run: $n is listed $c times in scripts/ci/e2e-groups.txt (add one line: '<group> $n', or 'excluded $n <reason>')" >&2
      bad=1
    fi
  done
  while read -r g s _; do
    [ -f "$ROOT/scripts/$s" ] || { echo "e2e-run: $s is listed but scripts/$s does not exist" >&2; bad=1; }
    if [ "$g" = "check" ] || [ "$g" = "cleanup" ]; then
      echo "e2e-run: group '$g' (for $s) is a reserved subcommand" >&2
      bad=1
    elif [ "$g" = excluded ]; then
      [ -n "$(entries | awk -v s="$s" '$2 == s && $1 == "excluded" && NF > 2')" ] || { echo "e2e-run: excluded $s needs a reason" >&2; bad=1; }
    else
      local g_ere
      g_ere=$(escape_ere "$g")
      if ! grep -qE "^[[:space:]]*-[[:space:]]*\{[^}]*group:[[:space:]]*${g_ere}[,[:space:]}]" "$WORKFLOW" \
        && ! grep -qE "^[[:space:]]*run:[[:space:]]*(bash[[:space:]]+)?scripts/ci/e2e-run\.sh[[:space:]]+${g_ere}([[:space:]]*(#.*)?)$" "$WORKFLOW"; then
        echo "e2e-run: group '$g' (for $s) is not in the e2e matrix or a dedicated e2e job of $WORKFLOW" >&2
        bad=1
      fi
    fi
  done < <(entries)
  return $bad
}

# Derive a per-worker fixture id that stays <= 39 chars while preserving the trailing 8-hex hash.
worker_fixture_id() {
  local base_fid=${1:-} slot=${2:-1}
  local _head _hash
  if [ -z "$base_fid" ]; then
    printf 'e2e-s%s' "$slot"
  elif [[ "$base_fid" == *-* ]]; then
    _hash=${base_fid##*-}
    _head=${base_fid%-*}
    printf '%s' "${_head:0:26}-s${slot}-${_hash}"
  else
    printf '%s' "${base_fid:0:35}-s${slot}"
  fi
}

escape_ere() {
  printf '%s' "$1" | sed -e 's/[.[\\*^$()+?{|]/\\&/g'
}

fixtures_stop() {
  [ "${E2E_FIXTURES:-0}" = 1 ] || return 0
  bash "$SSH_FIXTURE" stop >/dev/null 2>&1 || true
  bash "$TELNET_FIXTURE" stop >/dev/null 2>&1 || true
  bash "$RESILIENT_FIXTURE" stop >/dev/null 2>&1 || true
  bash "$RD_FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
}

fixtures_stop_all() {
  fixtures_stop
  [ "${E2E_FIXTURES:-0}" = 1 ] || return 0
  local _head _hash _pat c n v
  if [ -z "${BASE_FID:-}" ]; then
    _pat='e2e-s[0-9]+'
  elif [[ "$BASE_FID" == *-* ]]; then
    _hash=$(escape_ere "${BASE_FID##*-}")
    _head=${BASE_FID%-*}
    _pat="$(escape_ere "${_head:0:26}")-s[0-9]+-${_hash}"
  else
    _pat="$(escape_ere "${BASE_FID:0:35}")-s[0-9]+"
  fi
  while IFS= read -r c; do
    [ -n "$c" ] && docker rm -f "$c" >/dev/null 2>&1 || true
  done < <(docker ps -a --format '{{.Names}}' 2>/dev/null | grep -E "^nekoterm-(telnet-|resilient-|rd-)?fixture-${_pat}(-|$)" || true)
  while IFS= read -r n; do
    [ -n "$n" ] && docker network rm "$n" >/dev/null 2>&1 || true
  done < <(docker network ls --format '{{.Name}}' 2>/dev/null | grep -E "^nekoterm-fixture-${_pat}-int$" || true)
  while IFS= read -r v; do
    [ -n "$v" ] && docker volume rm -f "$v" >/dev/null 2>&1 || true
  done < <(docker volume ls --filter label=nekoterm-ci=1 --format '{{.Name}}' 2>/dev/null | grep -E "^nekoterm-ci-${_pat}-" || true)
}

evaluate_script() {
  local s=$1 out=$2 log=$3 status=$4 secs=$5 res_out=${6:-}
  local checks nfail nskip allowed why="" script_failed=0 summary_line has_xwd=""
  checks=$(grep -cE '^(ok:|PASS)' "$log")
  nfail=$(grep -cE '^FAIL' "$log")
  grep -E '^skip' "$log" >"$log.skips" || true
  while IFS= read -r allowed; do
    [ -n "$allowed" ] && { grep -vF -- "$allowed" "$log.skips" >"$log.skips2"; mv "$log.skips2" "$log.skips"; }
  done < <(allowed_skips "$s")
  nskip=$(wc -l <"$log.skips")
  rm -f "$log.skips"
  [ "$status" -eq 0 ] || why="exit status $status"
  [ "$checks" -gt 0 ] || why="${why:+$why, }reported no checks"
  [ "$nfail" -eq 0 ] || why="${why:+$why, }$nfail FAIL line(s)"
  [ "$nskip" -eq 0 ] || why="${why:+$why, }$nskip skipped check(s)"
  if [ -n "$why" ]; then
    script_failed=1
    summary_line="FAILED  $s: $why ($checks ok, ${secs}s)"
  else
    summary_line="passed  $s: $checks checks, ${secs}s"
  fi
  if [ -d "$out" ]; then
    if [ "$script_failed" -ne 0 ]; then
      has_xwd=$(find "$out" -type f -name '*.xwd' 2>/dev/null || true)
      if [ -n "$has_xwd" ]; then
        python3 "$ROOT/scripts/xwd2png.py" --batch "$out" || true
      fi
    else
      find "$out" -type f -name '*.xwd' -delete 2>/dev/null || true
    fi
  fi
  # The 300 MB download of e2e-sftp-browser and the like are not worth uploading.
  find "$out" -type f -size +5M -delete 2>/dev/null
  # Sockets, pipes and links (the app's control socket, the fake serial device) make the artifact
  # upload fail.
  find "$out" ! -type f ! -type d -delete 2>/dev/null
  if [ -n "$res_out" ]; then
    printf '%s\n%s\n%s\n' "$script_failed" "$why" "$summary_line" >"$res_out"
  else
    summary+=("$summary_line")
    if [ "$script_failed" -ne 0 ]; then
      failed=1
      echo "e2e-run: FAILED $s: $why"
      grep -E '^(FAIL|skip)' "$log" | head -20
    fi
  fi
}

resolve_update_fixture_bin() {
  if [ -n "${NEKOTERM_UPDATE_FIXTURE_BIN:-}" ]; then
    printf '%s\n' "$NEKOTERM_UPDATE_FIXTURE_BIN"
  elif [ -x "$ROOT/target/release/nekoterm-update-fixture" ]; then
    printf '%s\n' "$ROOT/target/release/nekoterm-update-fixture"
  elif [ -x "$ROOT/target/update-hooks/release/nekoterm-update-fixture" ]; then
    printf '%s\n' "$ROOT/target/update-hooks/release/nekoterm-update-fixture"
  fi
}

resolve_update_nekoterm_bin() {
  if [ -x "$ROOT/target/update-hooks/release/nekoterm" ]; then
    printf '%s\n' "$ROOT/target/update-hooks/release/nekoterm"
  elif [ -x "$ROOT/target/release/nekoterm" ]; then
    case "$("$ROOT/target/release/nekoterm" --version 2>&1)" in
      *"update test hooks"*) printf '%s\n' "$ROOT/target/release/nekoterm" ;;
    esac
  fi
}

check_nekoterm_test_hooks() {
  local bin=${1:-$ROOT/target/release/nekoterm}
  [ -x "$bin" ] || { echo "e2e-run: ${bin#"$ROOT/"} is not built" >&2; return 1; }
  # The binary must be the e2e build (cargo feature `test-hooks` or `update-test-hooks`, which
  # implies `test-hooks`). For non-update scripts, `run_script_cmd` unsets all
  # `NEKOTERM_UPDATE_TEST_*` variables so update hooks remain inert; `scripts/ci/check-no-test-hooks.sh`
  # separately gates that normal and release builds have neither feature.
  case "$("$bin" --version 2>&1)" in
    *"test hooks"*) return 0 ;;
    *) echo "e2e-run: ${bin#"$ROOT/"} was built without the cargo feature test-hooks (cargo build --release -p nekoterm --features test-hooks); the scripts need its overrides" >&2; return 1 ;;
  esac
}

configure_e2e_env() {
  # A short prefix in front of every line would hide the script's own output; keep it plain.
  export DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-unix:path=/nonexistent}
  export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2>/dev/null | head -1)}
  export LP_NUM_THREADS=${LP_NUM_THREADS:-2}
  export NEKOTERM_E2E_DEFER_PNG=${NEKOTERM_E2E_DEFER_PNG:-1}
  export NEKOTERM_XINPUT_TYPE_DELAY=${NEKOTERM_XINPUT_TYPE_DELAY:-0.01}
  export NEKOTERM_XINPUT_KEY_DELAY=${NEKOTERM_XINPUT_KEY_DELAY:-0.02}
  # As root, real sudo never asks for a password, so e2e-logging.sh would skip its sudo-prompt case;
  # the stand-in asks like sudo does. Non-root runs (a developer's machine) use the real one.
  [ "$(id -u)" != 0 ] || export PATH="$ROOT/scripts/ci/shims:$PATH"
  # When pre-built seed/fixture test binaries are present (uploaded by the `build` job in CI), route
  # `cargo test ... -- --ignored` directly to them with no Cargo build/cache.
  if [ -z "${NEKOTERM_SEED_BIN:-}" ] && [ -x "$ROOT/target/release/nekoterm-seed-tests" ]; then
    export NEKOTERM_SEED_BIN="$ROOT/target/release/nekoterm-seed-tests"
  fi
  local fixture_bin
  fixture_bin=$(resolve_update_fixture_bin)
  if [ -n "$fixture_bin" ]; then
    export NEKOTERM_UPDATE_FIXTURE_BIN="$fixture_bin"
  fi
  if { [ -n "${NEKOTERM_SEED_BIN:-}" ] && [ -x "$NEKOTERM_SEED_BIN" ]; } \
     || { [ -n "${NEKOTERM_UPDATE_FIXTURE_BIN:-}" ] && [ -x "$NEKOTERM_UPDATE_FIXTURE_BIN" ]; }; then
    export PATH="$ROOT/scripts/ci/shims-seed:$PATH"
  fi
}

run_script_cmd() {
  local s=$1 out=$2
  local prefix=() env_prefix=() update_bin=""
  if [ "$(id -u)" = 0 ] && wants_drop_dac "$s"; then prefix=(setpriv --bounding-set=-dac_override); fi
  if [ "$s" = "e2e-update.sh" ]; then
    update_bin=$(resolve_update_nekoterm_bin)
    if [ -n "$update_bin" ]; then
      env_prefix=(env "NEKOTERM_BIN=$update_bin")
    fi
    timeout -k 30 "${E2E_SCRIPT_TIMEOUT:-1500}" "${env_prefix[@]}" "${prefix[@]}" bash "$ROOT/scripts/$s" "$out"
  else
    (
      unset NEKOTERM_UPDATE_TEST_BASE NEKOTERM_UPDATE_TEST_KEY NEKOTERM_UPDATE_TEST_TARGET \
        NEKOTERM_UPDATE_TEST_DELAY_MS NEKOTERM_UPDATE_TEST_INSTALLER_LOG NEKOTERM_UPDATE_TEST_INSTALLER_FAIL
      timeout -k 30 "${E2E_SCRIPT_TIMEOUT:-1500}" "${prefix[@]}" bash "$ROOT/scripts/$s" "$out"
    )
  fi
}

# Allow unit tests to source helper functions without executing the CLI entrypoint.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

E2E_JOBS=${E2E_JOBS:-1}
case "$E2E_JOBS" in
  '' | *[!0-9]*)
    echo "e2e-run: E2E_JOBS must be a positive integer (got '$E2E_JOBS')" >&2
    exit 2
    ;;
esac
if [ "$E2E_JOBS" -lt 1 ]; then
  echo "e2e-run: E2E_JOBS must be a positive integer (got '$E2E_JOBS')" >&2
  exit 2
fi

if [ "${E2E_FIXTURES:-0}" = 1 ]; then
  # shellcheck source=scripts/ci/fixture-id.sh
  . "$ROOT/scripts/ci/fixture-id.sh"
  export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
  # Groups on one container host build the fixture images at the same time: a tag per run keeps one
  # group's build (or removal) from touching the image another group is starting containers from.
  # Preserve digest-pinned pre-baked registry images when provided by CI.
  export NEKOTERM_FIXTURE_IMAGE="${NEKOTERM_FIXTURE_IMAGE:-nekoterm-sshd-fixture:${NEKOTERM_FIXTURE_ID:-e2e}}"
  export NEKOTERM_TELNET_IMAGE="${NEKOTERM_TELNET_IMAGE:-nekoterm-telnetd-fixture:${NEKOTERM_FIXTURE_ID:-e2e}}"
  export NEKOTERM_RESILIENT_IMAGE="${NEKOTERM_RESILIENT_IMAGE:-nekoterm-resilient-fixture:${NEKOTERM_FIXTURE_ID:-e2e}}"
  export NEKOTERM_RD_IMAGE="${NEKOTERM_RD_IMAGE:-nekoterm-rd-fixture:${NEKOTERM_FIXTURE_ID:-e2e}}"
  # Only reuse locally-built images when tagged with a unique per-run id (removed by cleanup).
  # Digest-pinned @sha256:* refs are handled individually by each fixture script without needing
  # NEKOTERM_FIXTURE_REUSE_IMAGE=1, so a drifted fixture falling back to a static :e2e tag still rebuilds.
  [ -z "${NEKOTERM_FIXTURE_ID:-}" ] || export NEKOTERM_FIXTURE_REUSE_IMAGE=1
  export NEKOTERM_FIXTURE_MODERN_ONLY=${NEKOTERM_FIXTURE_MODERN_ONLY:-1}
fi
BASE_FID=${NEKOTERM_FIXTURE_ID:-}

case "${1:-}" in
  "") echo "usage: $0 GROUP|check|cleanup" >&2; exit 2 ;;
  check) check_list && echo "e2e-run: scripts/e2e*.sh and e2e-groups.txt agree"; exit $? ;;
  cleanup)
    fixtures_stop_all
    if [ "${E2E_FIXTURES:-0}" = 1 ]; then
      # Never delete shared digest-pinned pre-baked registry images so subsequent jobs reuse them.
      for img in "$NEKOTERM_FIXTURE_IMAGE" "$NEKOTERM_TELNET_IMAGE" "$NEKOTERM_RESILIENT_IMAGE" "$NEKOTERM_RD_IMAGE"; do
        case "$img" in
          *@sha256:*) ;;
          *) docker rmi -f "$img" >/dev/null 2>&1 || true ;;
        esac
      done
    fi
    exit 0 ;;
esac

GROUP=$1
check_list || exit 1
scripts=$(entries | awk -v g="$GROUP" '$1 == g { print $2 }')
[ -n "$scripts" ] || { echo "e2e-run: no script in group '$GROUP'" >&2; exit 1; }

configure_e2e_env
check_nekoterm_test_hooks "$ROOT/target/release/nekoterm" || exit 1

remove_active_at() {
  local pos=$1 i
  local new_pids=() new_idxs=() new_scripts=() new_logs=()
  for ((i = 0; i < ${#active_pids[@]}; i++)); do
    [ "$i" -eq "$pos" ] && continue
    new_pids+=("${active_pids[$i]}")
    new_idxs+=("${active_idxs[$i]}")
    new_scripts+=("${active_scripts[$i]}")
    new_logs+=("${active_logs[$i]}")
  done
  active_pids=("${new_pids[@]+"${new_pids[@]}"}")
  active_idxs=("${new_idxs[@]+"${new_idxs[@]}"}")
  active_scripts=("${new_scripts[@]+"${new_scripts[@]}"}")
  active_logs=("${new_logs[@]+"${new_logs[@]}"}")
}

reap_one_worker() {
  [ "${#active_pids[@]}" -gt 0 ] || return 0
  local done_pid="" pos=-1 i idx s log res_file res_failed res_why res_summary
  if [ "${BASH_VERSINFO[0]}" -gt 5 ] || { [ "${BASH_VERSINFO[0]}" -eq 5 ] && [ "${BASH_VERSINFO[1]}" -ge 1 ]; }; then
    wait -n -p done_pid "${active_pids[@]}" || true
    for ((i = 0; i < ${#active_pids[@]}; i++)); do
      if [ "${active_pids[$i]}" = "$done_pid" ]; then
        pos=$i
        break
      fi
    done
  fi
  if [ "$pos" -lt 0 ]; then
    while [ "$pos" -lt 0 ]; do
      for ((i = 0; i < ${#active_idxs[@]}; i++)); do
        if [ -f "$OUTROOT/.result.${active_idxs[$i]}" ] || ! kill -0 "${active_pids[$i]}" 2>/dev/null; then
          pos=$i
          break
        fi
      done
      [ "$pos" -ge 0 ] || sleep 0.2
    done
    wait "${active_pids[$pos]}" 2>/dev/null || true
  fi

  idx=${active_idxs[$pos]}
  s=${active_scripts[$pos]}
  log=${active_logs[$pos]}
  res_file="$OUTROOT/.result.$idx"

  echo "::group::$s"
  [ -f "$log" ] && cat "$log"
  echo "::endgroup::"

  if [ -f "$res_file" ]; then
    {
      IFS= read -r res_failed || res_failed=1
      IFS= read -r res_why || res_why=""
      IFS= read -r res_summary || res_summary="FAILED  $s: missing summary"
    } <"$res_file"
    rm -f "$res_file"
  else
    res_failed=1
    res_why="worker exited without writing result"
    res_summary="FAILED  $s: $res_why"
  fi

  summary+=("$res_summary")
  if [ "$res_failed" != 0 ]; then
    failed=1
    echo "e2e-run: FAILED $s: $res_why"
    [ -f "$log" ] && grep -E '^(FAIL|skip)' "$log" | head -20 || true
  fi
  remove_active_at "$pos"
}

active_pids=()
cleanup_run() {
  local p
  for p in "${active_pids[@]+"${active_pids[@]}"}"; do
    kill "$p" 2>/dev/null || true
  done
  for p in "${active_pids[@]+"${active_pids[@]}"}"; do
    wait "$p" 2>/dev/null || true
  done
  rm -f "$OUTROOT"/.result.*
  fixtures_stop_all
}
trap cleanup_run EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -p "$OUTROOT"
# Group time budget: no script is started after this many seconds (the job limit is 40 minutes). Scripts left
# over are listed as "NOT RUN" and count as a failure.
BUDGET=${E2E_GROUP_BUDGET:-1800}
T_START=$(date +%s)
summary=()
failed=0

if [ "$E2E_JOBS" -eq 1 ]; then
  for s in $scripts; do
    if [ $(($(date +%s) - T_START)) -ge "$BUDGET" ]; then
      failed=1
      summary+=("NOT RUN $s: the group's ${BUDGET}s budget was used up")
      continue
    fi
    name=${s%.sh}
    out=$OUTROOT/$name
    log=$OUTROOT/$name.log
    rm -rf "$out"
    fixtures_stop
    echo "::group::$s"
    echo "e2e-run: $s starts at $(date -u +%H:%M:%S)"
    t0=$(date +%s)
    run_script_cmd "$s" "$out" 2>&1 | tee "$log"
    status=${PIPESTATUS[0]}
    secs=$(($(date +%s) - t0))
    echo "::endgroup::"
    fixtures_stop
    evaluate_script "$s" "$out" "$log" "$status" "$secs"
  done
else
  # Pre-build fixture images once before parallel workers start so workers never race on `docker build`.
  # Only skip building when BASE_FID is non-empty (unique per-run image tag); local runs without an id
  # rebuild once per invocation so Dockerfile edits take effect.
  if [ "${E2E_FIXTURES:-0}" = 1 ]; then
    need_ssh_img=0
    need_telnet_img=0
    need_resilient_img=0
    need_rd_img=0
    for s in $scripts; do
      grep -q 'fixture/fixture\.sh' "$ROOT/scripts/$s" && need_ssh_img=1
      grep -q 'telnet-fixture\.sh' "$ROOT/scripts/$s" && need_telnet_img=1
      grep -q 'resilient-fixture\.sh' "$ROOT/scripts/$s" && need_resilient_img=1
      grep -q 'rd-fixture\.sh' "$ROOT/scripts/$s" && need_rd_img=1
    done
    if [ "$need_ssh_img" = 1 ]; then
      if [[ "$NEKOTERM_FIXTURE_IMAGE" == *@sha256:* ]]; then
        if ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_FIXTURE_IMAGE" >/dev/null 2>&1; then
          echo "e2e-run: pulling pre-baked $NEKOTERM_FIXTURE_IMAGE"
          "$NEKOTERM_FIXTURE_RUNTIME" pull -q "$NEKOTERM_FIXTURE_IMAGE" >/dev/null \
            || { echo "e2e-run: failed to pull $NEKOTERM_FIXTURE_IMAGE" >&2; exit 1; }
        fi
      elif [ -z "${BASE_FID:-}" ] || ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_FIXTURE_IMAGE" >/dev/null 2>&1; then
        echo "e2e-run: pre-building $NEKOTERM_FIXTURE_IMAGE"
        "$NEKOTERM_FIXTURE_RUNTIME" build -q -t "$NEKOTERM_FIXTURE_IMAGE" "$ROOT/crates/nekoterm-core/tests/fixture" >/dev/null \
          || { echo "e2e-run: failed to build $NEKOTERM_FIXTURE_IMAGE" >&2; exit 1; }
      fi
    fi
    if [ "$need_telnet_img" = 1 ]; then
      if [[ "$NEKOTERM_TELNET_IMAGE" == *@sha256:* ]]; then
        if ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_TELNET_IMAGE" >/dev/null 2>&1; then
          echo "e2e-run: pulling pre-baked $NEKOTERM_TELNET_IMAGE"
          "$NEKOTERM_FIXTURE_RUNTIME" pull -q "$NEKOTERM_TELNET_IMAGE" >/dev/null \
            || { echo "e2e-run: failed to pull $NEKOTERM_TELNET_IMAGE" >&2; exit 1; }
        fi
      elif [ -z "${BASE_FID:-}" ] || ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_TELNET_IMAGE" >/dev/null 2>&1; then
        echo "e2e-run: pre-building $NEKOTERM_TELNET_IMAGE"
        "$NEKOTERM_FIXTURE_RUNTIME" build -q -t "$NEKOTERM_TELNET_IMAGE" "$ROOT/crates/nekoterm-core/tests/fixture/telnet" >/dev/null \
          || { echo "e2e-run: failed to build $NEKOTERM_TELNET_IMAGE" >&2; exit 1; }
      fi
    fi
    if [ "$need_resilient_img" = 1 ]; then
      if [[ "$NEKOTERM_RESILIENT_IMAGE" == *@sha256:* ]]; then
        if ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_RESILIENT_IMAGE" >/dev/null 2>&1; then
          echo "e2e-run: pulling pre-baked $NEKOTERM_RESILIENT_IMAGE"
          "$NEKOTERM_FIXTURE_RUNTIME" pull -q "$NEKOTERM_RESILIENT_IMAGE" >/dev/null \
            || { echo "e2e-run: failed to pull $NEKOTERM_RESILIENT_IMAGE" >&2; exit 1; }
        fi
      elif [ -z "${BASE_FID:-}" ] || ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_RESILIENT_IMAGE" >/dev/null 2>&1; then
        echo "e2e-run: pre-building $NEKOTERM_RESILIENT_IMAGE"
        "$NEKOTERM_FIXTURE_RUNTIME" build -q -t "$NEKOTERM_RESILIENT_IMAGE" "$ROOT/crates/nekoterm-core/tests/fixture/resilient" >/dev/null \
          || { echo "e2e-run: failed to build $NEKOTERM_RESILIENT_IMAGE" >&2; exit 1; }
      fi
    fi
    if [ "$need_rd_img" = 1 ]; then
      if [[ "$NEKOTERM_RD_IMAGE" == *@sha256:* ]]; then
        if ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_RD_IMAGE" >/dev/null 2>&1; then
          echo "e2e-run: pulling pre-baked $NEKOTERM_RD_IMAGE"
          "$NEKOTERM_FIXTURE_RUNTIME" pull -q "$NEKOTERM_RD_IMAGE" >/dev/null \
            || { echo "e2e-run: failed to pull $NEKOTERM_RD_IMAGE" >&2; exit 1; }
        fi
      elif [ -z "${BASE_FID:-}" ] || ! "$NEKOTERM_FIXTURE_RUNTIME" image inspect "$NEKOTERM_RD_IMAGE" >/dev/null 2>&1; then
        echo "e2e-run: pre-building $NEKOTERM_RD_IMAGE"
        "$NEKOTERM_FIXTURE_RUNTIME" build -q -t "$NEKOTERM_RD_IMAGE" "$ROOT/crates/nekoterm-core/tests/fixture/rd" >/dev/null \
          || { echo "e2e-run: failed to build $NEKOTERM_RD_IMAGE" >&2; exit 1; }
      fi
    fi
    export NEKOTERM_FIXTURE_REUSE_IMAGE=1
  fi

  rm -f "$OUTROOT"/.result.*
  active_pids=()
  active_idxs=()
  active_scripts=()
  active_logs=()
  idx=0

  for s in $scripts; do
    while [ "${#active_pids[@]}" -ge "$E2E_JOBS" ]; do
      reap_one_worker
    done
    if [ $(($(date +%s) - T_START)) -ge "$BUDGET" ]; then
      failed=1
      summary+=("NOT RUN $s: the group's ${BUDGET}s budget was used up")
      continue
    fi

    idx=$((idx + 1))
    name=${s%.sh}
    out=$OUTROOT/$name
    log=$OUTROOT/$name.log
    rm -rf "$out" "$OUTROOT/.result.$idx" "$OUTROOT/.result.$idx.tmp"

    (
      # Assign a disjoint Xvfb display per worker slot so launches need no 2s stagger.
      export NEKOTERM_E2E_DISPLAY=$((100 + idx * 10))
      if [ "${E2E_FIXTURES:-0}" = 1 ]; then
        export NEKOTERM_FIXTURE_ID
        NEKOTERM_FIXTURE_ID=$(worker_fixture_id "$BASE_FID" "$idx")
        export NEKOTERM_FIXTURE_DIR="$out/ssh-fixture"
      fi
      trap fixtures_stop EXIT
      fixtures_stop
      {
        echo "e2e-run: $s starts at $(date -u +%H:%M:%S) (slot $idx${NEKOTERM_FIXTURE_ID:+, fid=$NEKOTERM_FIXTURE_ID})"
        t0=$(date +%s)
        run_script_cmd "$s" "$out"
        status=$?
        secs=$(($(date +%s) - t0))
      } >"$log" 2>&1
      fixtures_stop
      evaluate_script "$s" "$out" "$log" "$status" "$secs" "$OUTROOT/.result.$idx.tmp"
      mv -f "$OUTROOT/.result.$idx.tmp" "$OUTROOT/.result.$idx"
    ) &
    active_pids+=($!)
    active_idxs+=("$idx")
    active_scripts+=("$s")
    active_logs+=("$log")
  done

  while [ "${#active_pids[@]}" -gt 0 ]; do
    reap_one_worker
  done
  rm -f "$OUTROOT"/.result.*
fi

echo
echo "e2e-run: group $GROUP"
printf '  %s\n' "${summary[@]}"
exit $failed
