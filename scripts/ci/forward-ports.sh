#!/usr/bin/env bash
# Forward 127.0.0.1:PORT in the job container to PORT on the container host,
# where docker-socket runners publish container ports (see
# docker-publish-all.sh, which calls this for every port it reports). Each port
# is forwarded to the same number so tests that connect to
# 127.0.0.1:<published port> work unchanged. Idempotent: a port that already
# has a listener is left alone.
#
#   scripts/ci/forward-ports.sh PORT...
#
# Forwarders run in the background (own session); they die with the job container.
set -euo pipefail
HOST=${DOCKER_PUBLISHED_HOST:-host.containers.internal}
for p in "$@"; do
  [ -n "$p" ] || continue
  if (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then
    # Something already listens here, probably our forwarder.
    continue
  fi
  setsid nohup socat "TCP-LISTEN:$p,bind=127.0.0.1,fork,reuseaddr" "TCP:$HOST:$p" \
    </dev/null >/dev/null 2>&1 &
done
sleep 0.3
