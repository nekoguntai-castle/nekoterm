#!/usr/bin/env bash
# Verify that this job can run the throwaway-container fixtures the SSH
# integration tests need: build/run/stop containers, publish a port and reach it
# from the job on 127.0.0.1, bind-mount the workspace, and use an --internal
# network that only a second container can reach.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
HOST=${DOCKER_PUBLISHED_HOST:-host.containers.internal}
IMG=docker.io/library/alpine:3.20
A=nekoterm-ci-check-a
B=nekoterm-ci-check-b
NET=nekoterm-ci-check-int
DOCKER=$ROOT/scripts/ci/docker-publish-all.sh

cleanup() {
  docker rm -f "$A" "$B" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  docker volume ls -q --filter label=nekoterm-ci=1 | xargs -r docker volume rm -f >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup

echo "--- daemon"
docker version --format 'client {{.Client.Version}} server {{.Server.Version}}'
docker info >/dev/null

echo "--- run + published port (127.0.0.1 bind rewritten to 0.0.0.0)"
docker network create --internal "$NET" >/dev/null
"$DOCKER" run -d --rm --init --name "$A" -p 127.0.0.1::8080 "$IMG" \
  sh -c 'while true; do echo hi-a | nc -l -p 8080; done' >/dev/null
docker network connect --alias bastion "$NET" "$A"
docker run -d --rm --init --name "$B" --network "$NET" --network-alias inner "$IMG" \
  sh -c 'while true; do echo hi-b | nc -l -p 8080; done' >/dev/null
sleep 1
P=$(docker port "$A" 8080/tcp | head -1 | sed 's/.*://')
echo "published port: $P"

echo "--- reach published port from the job via $HOST"
out=$(timeout 5 bash -c "exec 3<>/dev/tcp/$HOST/$P && head -c5 <&3")
[ "${out:0:4}" = "hi-a" ] || { echo "unexpected: '$out'" >&2; exit 1; }

echo "--- forward to the job's 127.0.0.1 and reach it there"
"$ROOT/scripts/ci/forward-ports.sh" "$P"
out=$(timeout 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$P && head -c5 <&3")
[ "${out:0:4}" = "hi-a" ] || { echo "127.0.0.1 forward failed: '$out'" >&2; exit 1; }

echo "--- internal network: reachable from the other container, not from the job"
docker exec "$A" sh -c 'nc -w3 inner 8080 | head -c4' | grep -q hi-b
if timeout 3 bash -c 'exec 3<>/dev/tcp/inner/8080' 2>/dev/null; then
  echo "internal network is reachable from the job" >&2
  exit 1
fi

echo "--- host-path bind mounts (a plain bind mount of the workspace fails; the wrapper copies instead)"
if docker run --rm -v "$ROOT/scripts:/s:ro" "$IMG" true 2>/dev/null; then
  echo "plain bind mount of the workspace works"
else
  echo "plain bind mount of the workspace fails, as expected on this runner"
fi
"$DOCKER" run --rm -v "$ROOT/scripts:/s:ro" "$IMG" ls /s/ci/docker-check.sh
echo "wrapper volume copy works"

echo "--- docker build"
d=$(mktemp -d)
printf 'FROM %s\nRUN echo built\n' "$IMG" >"$d/Dockerfile"
"$DOCKER" build -q -t nekoterm-ci-check "$d" >/dev/null
docker run --rm --init nekoterm-ci-check echo "built image runs"
docker rmi nekoterm-ci-check >/dev/null 2>&1 || true
rm -rf "$d"

echo "docker check OK"
