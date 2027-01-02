#!/usr/bin/env bash
# Forward 127.0.0.1:PORT in the job container to PORT on the container host,
# where docker-socket runners publish container ports (see
# docker-publish-all.sh, which calls this for every port it reports). Each port
# is forwarded to the same number so tests that connect to
# 127.0.0.1:<published port> work unchanged. Idempotent: a port that already
# has a listener is left alone.
#
#   scripts/ci/forward-ports.sh [udp:]PORT...
#
# Forwarders run in the background (own session); they die with the job container.
set -euo pipefail
HOST=${DOCKER_PUBLISHED_HOST:-host.containers.internal}
for p in "$@"; do
  [ -n "$p" ] || continue
  # udp:PORT: one child per sender, so that a session keeps one source port towards the container.
  if [ "${p#udp:}" != "$p" ]; then
    p=${p#udp:}
    hex=$(printf '0100007F:%04X' "$p")
    if [ -r /proc/net/udp ] && grep -qi " $hex " /proc/net/udp 2>/dev/null; then
      # Something already listens on 127.0.0.1:$p, probably our forwarder.
      continue
    fi
    setsid nohup socat "UDP4-LISTEN:$p,bind=127.0.0.1,fork,reuseaddr" "UDP4:$HOST:$p" \
      </dev/null >/dev/null 2>&1 &
    continue
  fi
  if (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then
    # Something already listens here, probably our forwarder.
    continue
  fi
  setsid nohup socat "TCP-LISTEN:$p,bind=127.0.0.1,fork,reuseaddr" "TCP:$HOST:$p" \
    </dev/null >/dev/null 2>&1 &
done
sleep 0.3
