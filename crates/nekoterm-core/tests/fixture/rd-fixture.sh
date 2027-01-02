#!/bin/bash
# Test fixture for nekoterm-core's real-server remote desktop integration tests
# (tests/vnc_real.rs, tests/rdp_real.rs) and E2E GUI tests (scripts/e2e-remote-desktop.sh).
#
#   rd-fixture.sh start   build the image (once) and start TigerVNC (5901), x11vnc (5902),
#                         xrdp (3389), and FreeRDP shadow (3390) on free 127.0.0.1 ports
#   rd-fixture.sh stop    remove the container
#   rd-fixture.sh env     print KEY=VALUE lines describing the running fixture
#
# Names are namespaced ("nekoterm-rd-fixture-<id>", image "nekoterm-rd-fixture:1") so they never
# collide with other fixtures; the id derives from the checkout path so parallel checkouts stay
# isolated. Override with NEKOTERM_FIXTURE_ID / NEKOTERM_FIXTURE_RUNTIME / NEKOTERM_RD_IMAGE.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
RT=${NEKOTERM_FIXTURE_RUNTIME:-docker}
IMG=${NEKOTERM_RD_IMAGE:-nekoterm-rd-fixture:1}
FID=${NEKOTERM_FIXTURE_ID:-$(printf %s "$ROOT/target/rd-fixture" | cksum | cut -d' ' -f1)}
NAME=nekoterm-rd-fixture-$FID

running() { $RT inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null | grep -q true; }
port_of() { $RT port "$NAME" "$1" | head -1 | sed 's/.*://'; }

env_out() {
  echo "TIGERVNC_PORT=$(port_of 5901/tcp)"
  echo "X11VNC_PORT=$(port_of 5902/tcp)"
  echo "XRDP_PORT=$(port_of 3389/tcp)"
  echo "SHADOW_PORT=$(port_of 3390/tcp)"
  echo "VNC_PASSWORD=tester"
  echo "RDP_USER=tester"
  echo "RDP_PASSWORD=tester"
  echo "RD_CONTAINER=$NAME"
  echo "FIXTURE_RUNTIME=$RT"
}

start() {
  if ! running; then
    if [ "${NEKOTERM_FIXTURE_REUSE_IMAGE:-0}" != 1 ] || ! $RT image inspect "$IMG" >/dev/null 2>&1; then
      $RT build -q -t "$IMG" "$HERE/rd" >/dev/null
    fi
    $RT rm -f "$NAME" >/dev/null 2>&1 || true
    $RT run -d --rm --init --name "$NAME" --label "nekoterm-rd-fixture=$FID" \
      -p 127.0.0.1::5901 -p 127.0.0.1::5902 -p 127.0.0.1::3389 -p 127.0.0.1::3390 \
      "$IMG" >/dev/null
  fi
  local p1 p2 p3 p4
  for _ in $(seq 1 100); do
    p1=$(port_of 5901/tcp 2>/dev/null || true)
    p2=$(port_of 5902/tcp 2>/dev/null || true)
    p3=$(port_of 3389/tcp 2>/dev/null || true)
    p4=$(port_of 3390/tcp 2>/dev/null || true)
    if [ -n "$p1" ] && [ -n "$p2" ] && [ -n "$p3" ] && [ -n "$p4" ] \
        && $RT exec "$NAME" bash -c \
          '(exec 3<>/dev/tcp/127.0.0.1/5901 && head -c4 <&3 | grep -q "RFB ") && (exec 4<>/dev/tcp/127.0.0.1/5902 && head -c4 <&4 | grep -q "RFB ") && (exec 5<>/dev/tcp/127.0.0.1/3389) && (exec 6<>/dev/tcp/127.0.0.1/3390)' \
          >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  echo "rd fixture: remote desktop servers did not come up" >&2
  $RT logs "$NAME" >&2 || true
  exit 1
}

stop() { $RT rm -f "$NAME" >/dev/null 2>&1 || true; }

case "${1:-}" in
  start) start; env_out ;;
  stop) stop ;;
  env) env_out ;;
  *) echo "usage: $0 start|stop|env" >&2; exit 2 ;;
esac
