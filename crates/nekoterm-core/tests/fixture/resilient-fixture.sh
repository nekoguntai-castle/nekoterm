#!/bin/bash
# Test fixture for Mosh and Eternal Terminal (tests/resilient_*.rs and scripts/e2e-resilient.sh).
#
#   resilient-fixture.sh start   build the image (once), make throwaway keys and start one container
#   resilient-fixture.sh stop    remove the container and the generated files
#   resilient-fixture.sh env     print KEY=VALUE lines describing the running fixture
#
# One container (resilient/Dockerfile) with sshd, mosh-server and etserver. SSH and Eternal Terminal are published on
# free 127.0.0.1 ports. Mosh answers on the port it prints itself, so its UDP ports are published one to one: a range of
# UDP_COUNT ports, which the tests give to `mosh-server new -p`. Everything else lives under $NEKOTERM_RESILIENT_DIR
# (default <repo>/target/resilient-fixture). Names carry an id derived from that folder, as the other fixtures' do.
set -eu
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
DIR=${NEKOTERM_RESILIENT_DIR:-$ROOT/target/resilient-fixture}
RT=${NEKOTERM_FIXTURE_RUNTIME:-docker}
IMG=${NEKOTERM_RESILIENT_IMAGE:-nekoterm-resilient-fixture:1}
FID=${NEKOTERM_FIXTURE_ID:-$(printf %s "$DIR" | cksum | cut -d' ' -f1)}
NAME=nekoterm-resilient-fixture-$FID
UDP_COUNT=40

running() { $RT inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null | grep -q true; }
port_of() { $RT port "$NAME" "$1" | head -1 | sed 's/.*://'; }
label_of() { $RT inspect -f "{{index .Config.Labels \"$1\"}}" "$NAME"; }

start() {
  mkdir -p "$DIR/keys" "$DIR/server/hostkeys"
  [ -e "$DIR/keys/id_ed25519" ] || ssh-keygen -q -t ed25519 -N '' -C fixture-ed25519 -f "$DIR/keys/id_ed25519"
  [ -e "$DIR/server/hostkeys/ssh_host_ed25519_key" ] || ssh-keygen -q -t ed25519 -N '' -f "$DIR/server/hostkeys/ssh_host_ed25519_key"
  cat "$DIR/keys/id_ed25519.pub" > "$DIR/server/authorized_keys"
  if ! running; then
    case "$IMG" in
      *@sha256:*)
        if ! $RT image inspect "$IMG" >/dev/null 2>&1; then
          $RT pull -q "$IMG" >/dev/null
        fi
        ;;
      *)
        if [ "${NEKOTERM_FIXTURE_REUSE_IMAGE:-0}" != 1 ] || ! $RT image inspect "$IMG" >/dev/null 2>&1; then
          $RT build -q -t "$IMG" "$HERE/resilient" >/dev/null
        fi
        ;;
    esac
    # A range of UDP ports that is free: start at one derived from the id and try the following ones.
    local try low ok=0
    for try in $(seq 0 19); do
      # The id may be any text (CI names the run); a number from it picks the range.
      low=$(( 21000 + (($(printf %s "$FID" | cksum | cut -d' ' -f1) + try * 7) % 200) * UDP_COUNT ))
      $RT rm -f "$NAME" >/dev/null 2>&1 || true
      if $RT run -d --rm --init --name "$NAME" --label "nekoterm-resilient-fixture=$FID" \
          --label "nekoterm-udp-low=$low" -v "$DIR/server:/fixture:ro" \
          -p 127.0.0.1::22 -p 127.0.0.1::2022 \
          -p "127.0.0.1:$low-$((low + UDP_COUNT - 1)):$low-$((low + UDP_COUNT - 1))/udp" "$IMG" >/dev/null 2>"$DIR/run.err"; then
        ok=1; break
      fi
    done
    [ "$ok" = 1 ] || { echo "resilient fixture: could not start: $(cat "$DIR/run.err")" >&2; $RT rm -f "$NAME" >/dev/null 2>&1 || true; exit 1; }
  fi
  local i p
  for i in $(seq 400); do
    p=$(port_of 22/tcp 2>/dev/null || true)
    if [ -n "$p" ] && (exec 3<>/dev/tcp/127.0.0.1/"$p" && head -c4 <&3 | grep -q SSH-) 2>/dev/null \
        && $RT exec "$NAME" pgrep -x etserver >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.05
  done
  echo "resilient fixture: the servers did not come up" >&2; exit 1
}

env_out() {
  local low
  low=$(label_of nekoterm-udp-low)
  echo "FIXTURE_DIR=$DIR"
  echo "FIXTURE_RUNTIME=$RT"
  echo "RESILIENT_CONTAINER=$NAME"
  echo "PORT_SSH=$(port_of 22/tcp)"
  echo "PORT_ET=$(port_of 2022/tcp)"
  echo "UDP_LOW=$low"
  echo "UDP_HIGH=$((low + UDP_COUNT - 1))"
  echo "USER=tester"
  echo "PASSWORD=secret-pw"
}

stop() {
  $RT rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$DIR"
}

# On a CI docker-socket runner the ports are on the container host: the wrapper forwards TCP ports when they are asked
# for, and the UDP range is forwarded here.
forward_udp() {
  case "$RT" in
    */docker-publish-all.sh) ;;
    *) return 0 ;;
  esac
  [ -e "$DIR/udp-forwarded" ] && return 0
  local low i ports=()
  low=$(label_of nekoterm-udp-low)
  for i in $(seq 0 $((UDP_COUNT - 1))); do ports+=("udp:$((low + i))"); done
  "$(dirname "$RT")/forward-ports.sh" "${ports[@]}" </dev/null >/dev/null 2>&1
  : > "$DIR/udp-forwarded"
}

case "${1:-}" in
  start) start; forward_udp; env_out ;;
  stop) stop ;;
  env) env_out ;;
  *) echo "usage: $0 start|stop|env" >&2; exit 2 ;;
esac
