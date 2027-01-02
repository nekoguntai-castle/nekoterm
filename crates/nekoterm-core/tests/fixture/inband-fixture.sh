#!/bin/bash
# Test fixture for nekoterm-core's in-band transfer tests (tests/inband_*.rs).
#
#   inband-fixture.sh start   build the image (once) and start one container on a free 127.0.0.1 port
#   inband-fixture.sh stop    remove the container
#   inband-fixture.sh env     print KEY=VALUE lines describing the running fixture
#
# The container (Debian, image "nekoterm-inband-fixture:1") has lrzsz (rz sz rx sx rb sb), the
# trzsz reference tools (trz tsz) and an sshd (user tester / secret-pw, throwaway). The tests
# reach the same tools two ways: `docker exec -t` under a local PTY, and over SSH on the
# published port. Names are namespaced like the other fixtures ("nekoterm-inband-fixture-<id>",
# the id derives from the checkout path); override with NEKOTERM_FIXTURE_ID / NEKOTERM_FIXTURE_RUNTIME.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
RT=${NEKOTERM_FIXTURE_RUNTIME:-docker}
IMG=${NEKOTERM_INBAND_IMAGE:-nekoterm-inband-fixture:1}
FID=${NEKOTERM_FIXTURE_ID:-$(printf %s "$ROOT/target/inband-fixture" | cksum | cut -d' ' -f1)}
NAME=nekoterm-inband-fixture-$FID

env_out() {
  port=$($RT port "$NAME" 22/tcp | head -1 | sed 's/.*://')
  echo "INBAND_SSH_PORT=$port"
  echo "INBAND_CONTAINER=$NAME"
  echo "INBAND_RUNTIME=$RT"
  echo "FIXTURE_RUNTIME=$RT"
}

start() {
  if ! $RT image inspect "$IMG" >/dev/null 2>&1; then
    case "$IMG" in
      *@sha256:*) $RT pull -q "$IMG" >/dev/null ;;
      *) $RT build -q -t "$IMG" "$HERE/inband" >/dev/null ;;
    esac
  fi
  if ! $RT inspect "$NAME" >/dev/null 2>&1; then
    $RT run -d --name "$NAME" --label "nekoterm-inband-fixture=$FID" -p 127.0.0.1::22 "$IMG" >/dev/null
  fi
  port=$($RT port "$NAME" 22/tcp | head -1 | sed 's/.*://')
  for _ in $(seq 1 200); do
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
