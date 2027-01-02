#!/usr/bin/env bash
# Emit pre-baked registry fixture image refs into GITHUB_ENV (or stdout with --print)
# ONLY when each fixture's local Docker build context matches its recorded SHA-256 byte-for-byte.
# If a branch edits any fixture Dockerfile/entrypoint/source file, that fixture automatically
# falls back to building from the local tree.
#
# With --verify-pull: also performs best-effort `docker login` (when GITHUB_TOKEN is set) and
# verifies each matched digest-pinned image is present locally or pullable via `docker pull`
# before emitting its env var. If pulling fails (e.g. missing registry auth on a fork or runner),
# that fixture cleanly falls back to local `docker build` instead of failing the job.
#
# Usage:
#   CI_REGISTRY=nexus.tabineko.dev scripts/ci/prebaked-fixture-env.sh [--print] [--verify-pull]
set -euo pipefail

ROOT=${PREBAKED_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}
print_mode=0
verify_pull=0
for arg in "$@"; do
  case "$arg" in
    --print) print_mode=1 ;;
    --verify-pull) verify_pull=1 ;;
    *) echo "usage: $0 [--print] [--verify-pull]" >&2; exit 2 ;;
  esac
done

REG=${CI_REGISTRY:-}
if [ -z "$REG" ]; then
  echo "prebaked-fixture-env: CI_REGISTRY unset; fixtures will build locally" >&2
  exit 0
fi

pull_aborted=0
if [ "$verify_pull" -eq 1 ]; then
  if ! command -v docker >/dev/null 2>&1; then
    echo "prebaked-fixture-env: docker CLI not found; fixtures will build locally" >&2
    exit 0
  fi
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    if printf '%s' "$GITHUB_TOKEN" | docker login "$REG" -u "${GITHUB_ACTOR:-actions}" --password-stdin >/dev/null 2>&1; then
      echo "prebaked-fixture-env: authenticated docker CLI to $REG" >&2
    else
      echo "prebaked-fixture-env: docker login to $REG did not succeed; will check cached/anonymous pull" >&2
    fi
  fi
fi

emit() {
  local key=$1 val=$2
  if [ -n "${GITHUB_ENV:-}" ]; then
    printf '%s=%s\n' "$key" "$val" >> "$GITHUB_ENV"
  fi
  if [ "$print_mode" -eq 1 ]; then
    printf 'export %s=%q\n' "$key" "$val"
  fi
}

check_and_emit() {
  local label=$1 env_var=$2 image_ref=$3 want_sha=$4 dir=$5
  shift 5
  [ -d "$dir" ] || return 0
  local f
  for f in "$@"; do
    [ -f "$dir/$f" ] || return 0
  done
  local got_sha full_ref
  got_sha=$( (cd "$dir" && sha256sum "$@") | sha256sum | cut -d' ' -f1 )
  if [ "$got_sha" != "$want_sha" ]; then
    echo "prebaked-fixture-env: $label context changed ($got_sha != $want_sha) -> will build locally" >&2
    return 0
  fi
  full_ref="$REG/nekoguntai-castle/$image_ref"
  if [ "$verify_pull" -eq 1 ]; then
    if [ "$pull_aborted" -eq 1 ]; then
      echo "prebaked-fixture-env: $label skipped pull (registry unreachable/unauthorized) -> will build locally" >&2
      return 0
    fi
    if ! docker image inspect "$full_ref" >/dev/null 2>&1; then
      if ! docker pull -q "$full_ref" >/dev/null 2>&1; then
        echo "prebaked-fixture-env: $label pull failed for $full_ref -> falling back to local build" >&2
        pull_aborted=1
        return 0
      fi
    fi
  fi
  emit "$env_var" "$full_ref"
  echo "prebaked-fixture-env: $label context matches ($want_sha) -> using pre-baked image" >&2
}

check_and_emit sshd NEKOTERM_FIXTURE_IMAGE \
  "nekoterm-sshd-fixture@sha256:bd9dfb642f567a62ab2d7857396dd4fa340071580d097bf8a90de958d96182b3" \
  "7d5c8abd018e2b7698de1305b298d4c170c114ca4e79df234f20fc14e69962b6" \
  "$ROOT/crates/nekoterm-core/tests/fixture" Dockerfile entrypoint.sh pam_prompt.c

check_and_emit telnet NEKOTERM_TELNET_IMAGE \
  "nekoterm-telnetd-fixture@sha256:44ac1c738acbb56cf39291e8318b3c7764b5b9ad9c37b9182b3e7c4c3d334920" \
  "54dfc8618ae91098d8203335d59ba55078c6f94fb87ab94556454497582afbfc" \
  "$ROOT/crates/nekoterm-core/tests/fixture/telnet" Dockerfile

check_and_emit inband NEKOTERM_INBAND_IMAGE \
  "nekoterm-inband-fixture@sha256:2a6858ebc90c7f0c8841f251b4742bfc057172a1f7083182b22fb0761d0ba754" \
  "86575dddf72a4e0a65ae326fd19385524211d2bb7c4666a5e140115ec82e3b36" \
  "$ROOT/crates/nekoterm-core/tests/fixture/inband" Dockerfile

check_and_emit resilient NEKOTERM_RESILIENT_IMAGE \
  "nekoterm-resilient-fixture@sha256:2705e21dce0049e17b47b7f3c8e56c0ab7174b02574c6668a7190ff1e4886744" \
  "8ffc404d622ab68cdfb2162c1081c124771766811d93ea546621bf355aa6d19b" \
  "$ROOT/crates/nekoterm-core/tests/fixture/resilient" Dockerfile entrypoint.sh
