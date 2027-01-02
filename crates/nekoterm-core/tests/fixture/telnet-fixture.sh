#!/bin/bash
# Test fixture for nekoterm-core's telnet integration tests (separate from fixture.sh, which is SSH).
#
#   telnet-fixture.sh start   build the image (once) and start one telnetd container on a free 127.0.0.1 port
#   telnet-fixture.sh stop    remove the container
#   telnet-fixture.sh env     print KEY=VALUE lines describing the running fixture
#
# Names are namespaced ("nekoterm-telnet-fixture-<id>", image "nekoterm-telnetd-fixture:1") so they never
# collide with the SSH fixture; the id derives from the checkout path like fixture.sh, so parallel
# checkouts do not share containers. Override with NEKOTERM_FIXTURE_ID / NEKOTERM_FIXTURE_RUNTIME.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
RT=${NEKOTERM_FIXTURE_RUNTIME:-docker}
IMG=${NEKOTERM_TELNET_IMAGE:-nekoterm-telnetd-fixture:1}
FID=${NEKOTERM_FIXTURE_ID:-$(printf %s "$ROOT/target/telnet-fixture" | cksum | cut -d' ' -f1)}
NAME=nekoterm-telnet-fixture-$FID

env_out() {
  port=$($RT port "$NAME" 23/tcp | head -1 | sed 's/.*://')
  echo "TELNET_PORT=$port"
  echo "TELNET_CONTAINER=$NAME"
  echo "FIXTURE_RUNTIME=$RT"
}

start() {
  if ! $RT image inspect "$IMG" >/dev/null 2>&1; then
    case "$IMG" in
      *@sha256:*) $RT pull -q "$IMG" >/dev/null ;;
      *) $RT build -q -t "$IMG" "$HERE/telnet" >/dev/null ;;
    esac
  fi
  if ! $RT inspect "$NAME" >/dev/null 2>&1; then
    $RT run -d --name "$NAME" --label "nekoterm-telnet-fixture=$FID" -p 127.0.0.1::23 "$IMG" >/dev/null
  fi
  # Wait until it accepts connections.
  port=$($RT port "$NAME" 23/tcp | head -1 | sed 's/.*://')
  for _ in $(seq 1 100); do
    if (exec 3<>/dev/tcp/127.0.0.1/"$port") 2>/dev/null; then break; fi
    sleep 0.05
  done
}

stop() { $RT rm -f "$NAME" >/dev/null 2>&1 || true; }

case "${1:-}" in
  start) start; env_out ;;
  stop) stop ;;
  env) env_out ;;
  *) echo "usage: $0 start|stop|env" >&2; exit 2 ;;
esac
