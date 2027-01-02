#!/bin/bash
# Test fixture for nekoterm-core's SSH integration tests.
#
#   fixture.sh start   build the image (once), generate throwaway keys and start the containers
#   fixture.sh stop    remove the containers, the network and the generated files
#   fixture.sh env     print KEY=VALUE lines describing the running fixture
#
# Everything lives under $NEKOTERM_FIXTURE_DIR (default <repo>/target/ssh-fixture).
# Nothing here reads or writes the real ~/.ssh.
#
# Layout: container "bastion" runs several sshd instances on distinct ports
# (modern, legacy-only, publickey+kbdint chained). Container "inner" is only on
# an internal docker network that the host cannot reach; the only way to it is a
# jump through "bastion". Set NEKOTERM_FIXTURE_MODERN_ONLY=1 to generate only
# ed25519 keys and start only bastion:2201 (used by E2E scripts that only need
# the modern SSH port).
set -eu
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
DIR=${NEKOTERM_FIXTURE_DIR:-$ROOT/target/ssh-fixture}
RT=${NEKOTERM_FIXTURE_RUNTIME:-docker}
# CI groups that run at the same time on one container host set a tag of their own (scripts/ci/e2e-run.sh).
IMG=${NEKOTERM_FIXTURE_IMAGE:-nekoterm-sshd-fixture:1}
MODERN_ONLY=${NEKOTERM_FIXTURE_MODERN_ONLY:-0}
# One fixture per checkout: names carry an id derived from the fixture
# directory, so parallel checkouts (worktrees, CI jobs) never share or stop
# each other's containers. Override with NEKOTERM_FIXTURE_ID.
FID=${NEKOTERM_FIXTURE_ID:-$(printf %s "$DIR" | cksum | cut -d' ' -f1)}
LABEL=nekoterm-fixture-$FID
NET_INT=nekoterm-fixture-$FID-int
BASTION=nekoterm-fixture-$FID-bastion
INNER=nekoterm-fixture-$FID-inner
BASTION2=nekoterm-fixture-$FID-bastion-mp

gen() {
  if [ "$MODERN_ONLY" = 1 ]; then
    mkdir -p "$DIR/keys" "$DIR/bastion/hostkeys"
    cd "$DIR"
    [ -e keys/id_ed25519 ] || ssh-keygen -q -t ed25519 -N '' -C fixture-ed25519 -f keys/id_ed25519
    [ -e bastion/hostkeys/ssh_host_ed25519_key ] || ssh-keygen -q -t ed25519 -N '' -f bastion/hostkeys/ssh_host_ed25519_key
    cat keys/id_ed25519.pub > bastion/authorized_keys
    rm -f bastion/ca.pub bastion/sshd_2202.conf bastion/sshd_2203.conf bastion/sshd_2204.conf bastion/sshd_2205.conf
    cat > bastion/sshd_2201.conf <<'EOF'
HostKey /etc/fixture-ssh/ssh_host_ed25519_key
UsePAM yes
Subsystem sftp /usr/lib/ssh/sftp-server
PermitRootLogin no
AllowTcpForwarding yes
GatewayPorts no
PrintMotd no
StrictModes no
MaxStartups 200:30:400
PerSourcePenalties no
UseDNS no
LoginGraceTime 30
MaxSessions 100
ClientAliveInterval 0
AuthorizedKeysFile /home/tester/.ssh/authorized_keys
Port 2201
X11Forwarding yes
PidFile /run/sshd-2201.pid
PasswordAuthentication yes
KbdInteractiveAuthentication yes
PubkeyAuthentication yes
MaxAuthTries 6
EOF
    return 0
  fi
  mkdir -p "$DIR/keys" "$DIR/bastion/hostkeys" "$DIR/inner/hostkeys" "$DIR/mp/hostkeys"
  cd "$DIR"
  [ -e keys/id_ed25519 ] || ssh-keygen -q -t ed25519 -N '' -C fixture-ed25519 -f keys/id_ed25519
  [ -e keys/id_rsa ] || ssh-keygen -q -t rsa -b 2048 -N '' -C fixture-rsa -f keys/id_rsa
  [ -e keys/id_ecdsa ] || ssh-keygen -q -t ecdsa -b 256 -N '' -C fixture-ecdsa -f keys/id_ecdsa
  [ -e keys/id_enc ] || ssh-keygen -q -t ed25519 -N 'correct horse' -C fixture-enc -f keys/id_enc
  [ -e keys/id_cert ] || ssh-keygen -q -t ed25519 -N '' -C fixture-cert -f keys/id_cert
  [ -e keys/ca ] || ssh-keygen -q -t ed25519 -N '' -C fixture-ca -f keys/ca
  [ -e keys/id_cert-cert.pub ] || ssh-keygen -q -s keys/ca -I fixture-cert-id -n tester -V +1d keys/id_cert.pub
  # Key that is only accepted via the agent test (also in authorized_keys).
  [ -e keys/id_agent ] || ssh-keygen -q -t ed25519 -N '' -C fixture-agent -f keys/id_agent
  # Key in authorized_keys of no server.
  [ -e keys/id_unknown ] || ssh-keygen -q -t ed25519 -N '' -C fixture-unknown -f keys/id_unknown
  for d in bastion inner mp; do
    for t in ed25519 rsa ecdsa; do
      [ -e $d/hostkeys/ssh_host_${t}_key ] || ssh-keygen -q -t $t -N '' -f $d/hostkeys/ssh_host_${t}_key
    done
    cp keys/ca.pub $d/ca.pub
    cat keys/id_ed25519.pub keys/id_rsa.pub keys/id_ecdsa.pub keys/id_enc.pub keys/id_agent.pub > $d/authorized_keys
  done
  # Alternate host key for the "changed host key" test.
  [ -e keys/other_host_ed25519 ] || ssh-keygen -q -t ed25519 -N '' -f keys/other_host_ed25519
  common='HostKey /etc/fixture-ssh/ssh_host_ed25519_key
HostKey /etc/fixture-ssh/ssh_host_rsa_key
HostKey /etc/fixture-ssh/ssh_host_ecdsa_key
UsePAM yes
Subsystem sftp /usr/lib/ssh/sftp-server
PermitRootLogin no
AllowTcpForwarding yes
GatewayPorts no
PrintMotd no
StrictModes no
MaxStartups 200:30:400
PerSourcePenalties no
UseDNS no
LoginGraceTime 30
MaxSessions 100
ClientAliveInterval 0
TrustedUserCAKeys /etc/fixture-ssh/ca.pub
AuthorizedKeysFile /home/tester/.ssh/authorized_keys
'
  # 2201: modern defaults, everything on.
  printf '%sPort 2201\nX11Forwarding yes\nPidFile /run/sshd-2201.pid\nPasswordAuthentication yes\nKbdInteractiveAuthentication yes\nPubkeyAuthentication yes\nMaxAuthTries 6\n' "$common" > bastion/sshd_2201.conf
  # 2202: legacy algorithms only.
  printf '%sPort 2202\nPidFile /run/sshd-2202.pid\nPasswordAuthentication yes\nKbdInteractiveAuthentication no\nKexAlgorithms diffie-hellman-group14-sha1\nCiphers aes128-cbc\nMACs hmac-sha1\nHostKeyAlgorithms ssh-rsa\nPubkeyAcceptedAlgorithms ssh-rsa\n' "$common" > bastion/sshd_2202.conf
  # 2203: publickey then keyboard-interactive (partial success).
  printf '%sPort 2203\nPidFile /run/sshd-2203.pid\nPasswordAuthentication no\nKbdInteractiveAuthentication yes\nPubkeyAuthentication yes\nAuthenticationMethods publickey,keyboard-interactive\n' "$common" > bastion/sshd_2203.conf
  # 2204: keyboard-interactive only.
  printf '%sPort 2204\nPidFile /run/sshd-2204.pid\nPasswordAuthentication no\nPubkeyAuthentication no\nKbdInteractiveAuthentication yes\nAuthenticationMethods keyboard-interactive\n' "$common" > bastion/sshd_2204.conf
  # 2205: certificate-only (trusts only the CA; authorized_keys is empty).
  printf '%sPort 2205\nPidFile /run/sshd-2205.pid\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nAuthorizedKeysFile none\nAuthorizedPrincipalsFile none\n' "$common" > bastion/sshd_2205.conf
  # The inner host is a plain server on 22 (reachable only from the bastion).
  printf '%sPort 22\nPidFile /run/sshd-22.pid\nPasswordAuthentication yes\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\n' "$common" > inner/sshd_22.conf
  # The multi-prompt server runs in its own container (its PAM stack asks twice).
  printf '%sPort 2204\nPidFile /run/sshd-2204.pid\nPasswordAuthentication no\nPubkeyAuthentication no\nKbdInteractiveAuthentication yes\nAuthenticationMethods keyboard-interactive\n' "$common" > mp/sshd_2204.conf
}

running() { $RT inspect -f '{{.State.Running}}' "$1" 2>/dev/null | grep -q true; }

bastion_mode() { $RT inspect -f '{{index .Config.Labels "nekoterm-fixture-mode"}}' "$BASTION" 2>/dev/null || true; }

port_of() { $RT port "$1" "$2/tcp" | head -1 | sed 's/.*://'; }

start_containers() {
  # A running bastion (modern or full, since full is a strict superset) already satisfies modern-only;
  # return before gen() so we never clobber $DIR/bastion underneath a live container.
  if [ "$MODERN_ONLY" = 1 ] && running $BASTION && [ -e "$DIR/keys/id_ed25519" ]; then
    return 0
  fi
  if [ "$MODERN_ONLY" != 1 ] && running $BASTION && [ "$(bastion_mode)" = "full" ] && running $INNER && running $BASTION2 \
    && [ -e "$DIR/keys/id_ed25519" ] && [ -e "$DIR/keys/id_cert" ] \
    && [ -e "$DIR/keys/id_cert-cert.pub" ] && [ -e "$DIR/keys/other_host_ed25519.pub" ]; then
    return 0
  fi
  gen
  if [ "${NEKOTERM_FIXTURE_REUSE_IMAGE:-0}" != 1 ] || ! $RT image inspect "$IMG" >/dev/null 2>&1; then
    case "$IMG" in
      *@sha256:*)
        $RT image inspect "$IMG" >/dev/null 2>&1 || $RT pull -q "$IMG" >/dev/null
        ;;
      *)
        $RT build -q -t $IMG "$HERE" >/dev/null
        ;;
    esac
  fi
  if [ "$MODERN_ONLY" = 1 ]; then
    if ! running $BASTION; then
      $RT rm -f $BASTION >/dev/null 2>&1 || true
      $RT run -d --rm --init --name $BASTION --label $LABEL --label "nekoterm-fixture-mode=modern" \
        -e SKIP_FLOOD=1 \
        -v "$DIR/bastion:/fixture:ro" --tmpfs /quota:size=2m,mode=1777 \
        -p 127.0.0.1::2201 $IMG >/dev/null
    fi
    return 0
  fi
  $RT network inspect $NET_INT >/dev/null 2>&1 || $RT network create --internal $NET_INT >/dev/null
  if running $BASTION && [ "$(bastion_mode)" != "full" ]; then
    $RT rm -f $BASTION >/dev/null 2>&1 || true
  fi
  if ! running $BASTION; then
    $RT rm -f $BASTION >/dev/null 2>&1 || true
    $RT run -d --rm --init --name $BASTION --label $LABEL --label "nekoterm-fixture-mode=full" \
      -v "$DIR/bastion:/fixture:ro" --tmpfs /quota:size=2m,mode=1777 \
      -p 127.0.0.1::2201 -p 127.0.0.1::2202 -p 127.0.0.1::2203 -p 127.0.0.1::2204 -p 127.0.0.1::2205 $IMG >/dev/null
    $RT network connect --alias bastion $NET_INT $BASTION
  fi
  if ! running $INNER; then
    $RT rm -f $INNER >/dev/null 2>&1 || true
    $RT run -d --rm --init --name $INNER --label $LABEL -e SKIP_FLOOD=1 --network $NET_INT --network-alias inner -v "$DIR/inner:/fixture:ro" $IMG >/dev/null
  fi
  if ! running $BASTION2; then
    $RT rm -f $BASTION2 >/dev/null 2>&1 || true
    $RT run -d --rm --init --name $BASTION2 --label $LABEL -e SKIP_FLOOD=1 -e MULTI_PROMPT=1 -v "$DIR/mp:/fixture:ro" -p 127.0.0.1::2204 $IMG >/dev/null
  fi
}

wait_ready() {
  if [ "$MODERN_ONLY" = 1 ]; then
    for _ in $(seq 400); do
      ok=1
      p=$(port_of "$BASTION" 2201 2>/dev/null || true)
      [ -n "$p" ] && (exec 3<>/dev/tcp/127.0.0.1/$p && head -c4 <&3 | grep -q SSH-) 2>/dev/null || ok=0
      [ $ok = 1 ] && break
      sleep 0.05
    done
    [ $ok = 1 ] || { echo "fixture: sshd daemon did not come up" >&2; exit 1; }
    return 0
  fi
  # Wait for every daemon.
  for _ in $(seq 100); do
    ok=1
    for spec in "$BASTION 2201" "$BASTION 2202" "$BASTION 2203" "$BASTION 2204" "$BASTION 2205" "$BASTION2 2204"; do
      set -- $spec
      p=$(port_of "$1" "$2" 2>/dev/null || true)
      [ -n "$p" ] && (exec 3<>/dev/tcp/127.0.0.1/$p && head -c4 <&3 | grep -q SSH-) 2>/dev/null || ok=0
    done
    # The inner host is started after the bastion and is only reachable from it, so the checks above say nothing
    # about it. Wait until the bastion itself can reach inner:22 and sees an SSH banner; otherwise the first
    # ProxyJump test can race the inner sshd and fail with "server refused to open channel: ConnectFailed".
    $RT exec $BASTION bash -c 'exec 3<>/dev/tcp/inner/22 && head -c4 <&3 | grep -q SSH-' >/dev/null 2>&1 || ok=0
    [ $ok = 1 ] && break
    sleep 0.2
  done
  [ $ok = 1 ] || { echo "fixture: sshd daemons did not come up" >&2; exit 1; }
  sleep 0.5
}

start() {
  start_containers
  wait_ready
}

env_out() {
  echo "FIXTURE_DIR=$DIR"
  echo "FIXTURE_RUNTIME=$RT"
  echo "BASTION_CONTAINER=$BASTION"
  if [ "$MODERN_ONLY" = 1 ]; then
    echo "INNER_CONTAINER="
    echo "MP_CONTAINER="
    echo "PORT_MODERN=$(port_of $BASTION 2201)"
    echo "PORT_LEGACY="
    echo "PORT_PK_KBD="
    echo "PORT_KBD="
    echo "PORT_CERT="
    echo "PORT_KBD_MULTI="
    echo "FLOOD_SHA256="
  else
    echo "INNER_CONTAINER=$INNER"
    echo "MP_CONTAINER=$BASTION2"
    echo "PORT_MODERN=$(port_of $BASTION 2201)"
    echo "PORT_LEGACY=$(port_of $BASTION 2202)"
    echo "PORT_PK_KBD=$(port_of $BASTION 2203)"
    echo "PORT_KBD=$(port_of $BASTION 2204)"
    echo "PORT_CERT=$(port_of $BASTION 2205)"
    echo "PORT_KBD_MULTI=$(port_of $BASTION2 2204)"
    echo "FLOOD_SHA256=$($RT exec $BASTION cat /srv/flood.sha256)"
  fi
  echo "USER=tester"
  echo "PASSWORD=secret-pw"
}

stop() {
  $RT rm -f $BASTION $INNER $BASTION2 >/dev/null 2>&1 || true
  $RT network rm $NET_INT >/dev/null 2>&1 || true
  rm -rf "$DIR"
}

# Allow unit tests to source helper functions without executing the CLI entrypoint.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

case "${1:-}" in
  start) start; env_out ;;
  stop) stop ;;
  env) env_out ;;
  *) echo "usage: $0 start|stop|env" >&2; exit 2 ;;
esac
