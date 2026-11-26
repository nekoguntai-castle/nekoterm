#!/usr/bin/env bash
# `docker` wrapper for CI jobs on the docker-socket runners.
#
# The job runs in a container; the daemon (rootless podman) runs on the host.
# Two things written for a local daemon do not work from the job container:
#
#   1. `-p 127.0.0.1::PORT` binds the HOST's loopback, which the job container
#      cannot reach. Only ports published on 0.0.0.0 are reachable, via
#      host.containers.internal. This wrapper rewrites `-p 127.0.0.1:...` to
#      `-p 0.0.0.0:...` (scripts/ci/forward-ports.sh then maps them back onto the
#      job's own 127.0.0.1).
#   2. `-v /job/path:/dst` refers to a path on the HOST, and the job's workspace
#      is not at that path there (the daemon fails with "mkdir /workspace:
#      permission denied"). This wrapper copies the source into a throwaway
#      volume with `docker cp` and mounts that instead.
#
# Use it as the fixture runtime:  NEKOTERM_FIXTURE_RUNTIME=scripts/ci/docker-publish-all.sh
# Volumes it creates carry the label nekoterm-ci=1, and, when NEKOTERM_FIXTURE_ID is set (see
# fixture-id.sh), the id in their name and the label nekoterm-ci-run=<id>, so concurrent runs on one
# runner never reuse or remove each other's. Remove one run's with
#   docker volume ls -q --filter label=nekoterm-ci-run=$NEKOTERM_FIXTURE_ID | xargs -r docker volume rm -f
# (every one with label nekoterm-ci=1 when no id is set).
set -euo pipefail

HELPER_IMAGE=${CI_HELPER_IMAGE:-docker.io/library/alpine:3.20}

volume_for() { # SRC -> volume name, populated from SRC
  local src=$1 vol helper
  vol="nekoterm-ci-${NEKOTERM_FIXTURE_ID:+$NEKOTERM_FIXTURE_ID-}$(printf '%s' "$src" | sha256sum | cut -c1-16)"
  docker volume rm -f "$vol" >/dev/null 2>&1 || true
  docker volume create --label nekoterm-ci=1 ${NEKOTERM_FIXTURE_ID:+--label "nekoterm-ci-run=$NEKOTERM_FIXTURE_ID"} "$vol" >/dev/null
  helper=$(docker container create -v "$vol:/data" "$HELPER_IMAGE" true)
  docker cp "$src/." "$helper:/data" >/dev/null
  docker rm -f "$helper" >/dev/null
  printf '%s' "$vol"
}

args=()
volflag=0
for a in "$@"; do
  if [ "$volflag" = 1 ]; then
    volflag=0
    case "$a" in
      /*:*)
        src=${a%%:*}
        rest=${a#*:}
        a="$(volume_for "$src"):$rest"
        ;;
    esac
  else
    case "$a" in
      -v | --volume) volflag=1 ;;
      127.0.0.1:*) a="0.0.0.0:${a#127.0.0.1:}" ;;
    esac
  fi
  args+=("$a")
done
if [ "${args[0]:-}" = build ]; then
  # On some runner hosts `docker build` is buildx with a docker-container
  # driver: without --load the image stays in the build cache and `docker run`
  # cannot find it. Other hosts set DOCKER_BUILDKIT=0 (legacy builder, which
  # always loads the image and has no --load flag).
  help=$(docker build --help 2>&1 || true)
  case "$help" in
    *--load*) exec docker build --load "${args[@]:1}" ;;
    *) exec docker build "${args[@]:1}" ;;
  esac
fi
if [ "${args[0]:-}" = port ]; then
  # Whoever asks for a published port is about to connect to 127.0.0.1:PORT, so
  # make that work: forward it to the same port on the container host.
  out=$(docker "${args[@]}")
  ports=$(printf '%s\n' "$out" | sed -n 's/^[0-9.:]*:\([0-9][0-9]*\)$/\1/p')
  # shellcheck disable=SC2086
  [ -z "$ports" ] || "$(dirname "$0")/forward-ports.sh" $ports </dev/null >/dev/null 2>&1
  printf '%s\n' "$out"
  exit 0
fi
exec docker "${args[@]}"
