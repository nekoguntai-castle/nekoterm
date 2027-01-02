#!/bin/bash
# Mosh and Eternal Terminal end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a THROWAWAY data
# directory and HOME, an isolated (nonexistent) session bus, and the resilient fixture (sshd, mosh-server, etserver).
#
#   scripts/e2e-resilient.sh [output-dir]      (default: target/e2e-resilient)
#
# What was typed is proved by a file on the server that only the typed commands write.
#   1. Mosh: connect, type, no SSH connection stays open; the server is frozen and the tab says so; it comes back
#      and typing works; closing the tab leaves no server behind.
#   2. Eternal Terminal: connect, type, one connection to its port and none to SSH; `exit` ends the session.
#   3. Mosh on a UDP port that does not get through: the tab says which address did not answer.
#   4. Neither the one-time keys nor the server's start line reach the app log.
# The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-resilient}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640 E2E_READY_SIDEBAR=1 E2E_READY_SECS=10
. "$ROOT/scripts/lib-e2e.sh"
FIXTURE="$ROOT/crates/nekoterm-core/tests/fixture/resilient-fixture.sh"
export NEKOTERM_RESILIENT_DIR="$OUT/fixture"
cleanup_extra() { bash "$FIXTURE" stop >/dev/null 2>&1; }
eval "$(bash "$FIXTURE" start)" || { echo "FAIL: fixture"; exit 1; }
( cd "$ROOT" && NEKOTERM_SEED_PORT="$PORT_SSH" NEKOTERM_SEED_ET_PORT="$PORT_ET" NEKOTERM_SEED_UDP_LOW="$UDP_LOW" \
  NEKOTERM_SEED_UDP_HIGH="$UDP_HIGH" timeout 900 cargo test -q --release -p nekoterm-seed seed_resilient_bookmarks -- --ignored ) \
  >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications publickey
  IdentityFile $FIXTURE_DIR/keys/id_ed25519
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
for _ in $(seq 25); do ssh-keyscan -p "$PORT_SSH" 127.0.0.1 2>/dev/null | grep -v '^#' > "$OUT/known_hosts"; [ -s "$OUT/known_hosts" ] && break; sleep 0.2; done
export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export HOME="$OUT/home"; mkdir -p "$HOME"

in_server() { "$FIXTURE_RUNTIME" exec "$RESILIENT_CONTAINER" sh -c "$1"; }
MARK=/tmp/resilient-mark-$$
in_server "touch $MARK; chmod 666 $MARK" || { echo "FAIL: no marker file"; exit 1; }
ran() { in_server "grep -c '^$1\$' $MARK 2>/dev/null || true" | tr -d '\r\n'; }
until_ran() { for _ in $(seq $(( ${3:-20} * 5 ))); do [ "$(ran "$1")" -ge "$2" ] && return 0; sleep 0.2; done; return 1; }
type_line() { $XI type "$1"; key Return 0.3; }
# procs NAME: how many processes of that name the server has.
procs() { in_server "pgrep -c -x $1 || true" | tr -d '\r\n'; }
until_procs() { for _ in $(seq $(( ${3:-20} * 5 ))); do [ "$(procs "$1")" = "$2" ] && return 0; sleep 0.2; done; return 1; }
connect() { # connect BOOKMARK
  local n; n=$(log_count "E2E_EVENT ssh_state=connected"); pick "$1" 0.5
  wait_log_gt "E2E_EVENT ssh_state=connected" "$n" 30; sleep 0.8
  check "$1 connected" '[ "$(log_count "E2E_EVENT ssh_state=connected")" -gt "$n" ]'
}

start_app
# --- 1. Mosh
connect Mosh
type_line "echo one >> $MARK"
check "what is typed reaches the Mosh session" 'until_ran one 1'
shot m01-mosh
check "no SSH connection stays open" '[ "$(conns "$PORT_SSH")" = 0 ]'
check "one mosh-server runs" '[ "$(procs mosh-server)" = 1 ]'
in_server "pkill -STOP -x mosh-server"
sleep 12
shot m02-no-contact
in_server "pkill -CONT -x mosh-server"
sleep 5
shot m03-back
type_line "echo two >> $MARK"
check "typing works again after the silence" 'until_ran two 1'
key ctrl+shift+w 1
shot m04-close
# The app may ask before it closes a running session.
[ "$(procs mosh-server)" = 0 ] || key Return 1
check "closing the tab leaves no mosh-server" 'until_procs mosh-server 0'

# --- 2. Eternal Terminal
connect Eternal
type_line "echo three >> $MARK"
check "what is typed reaches the Eternal Terminal session" 'until_ran three 1'
shot e01-et
check "no SSH connection stays open" '[ "$(conns "$PORT_SSH")" = 0 ]'
check "one connection to the Eternal Terminal port" '[ "$(conns "$PORT_ET")" = 1 ]'
E0=$(log_count "E2E_EVENT ssh_state=closed"); E1=$(log_count "E2E_EVENT ssh_state=ended")
type_line "exit"
wait_for_end() { for _ in $(seq 100); do [ $(( $(log_count "E2E_EVENT ssh_state=closed") + $(log_count "E2E_EVENT ssh_state=ended") )) -gt $((E0 + E1)) ] && return 0; sleep 0.2; done; return 1; }
check "exit ends the session" 'wait_for_end'
sleep 1
shot e02-exit

# --- 3. nothing gets through
U0=$(log_count "E2E_EVENT link_unanswered=1")
pick Deaf 0.5
check "a UDP port that does not get through shows the no-answer strip" 'wait_log_gt "E2E_EVENT link_unanswered=1" "$U0" 25'
sleep 0.5
shot d01-no-answer
# Click "Connect with plain SSH" on the strip (top-right of the content pane in 1000x640).
C0=$(log_count "E2E_EVENT ssh_state=connected")
$XI click $((WX+900)) $((WY+64)); sleep 0.5
check "Connect with plain SSH recovers a blocked Mosh tab" 'wait_log_gt "E2E_EVENT ssh_state=connected" "$C0" 20'
sleep 0.8
type_line "echo four >> $MARK"
check "what is typed reaches the plain SSH fallback session" 'until_ran four 1'
check "plain SSH fallback keeps an SSH connection open" '[ "$(conns "$PORT_SSH")" -ge 1 ]'
shot d02-plain-ssh

# --- 4. secrets
check "no start line of a server in the app log" '! grep -aqE "MOSH CONNECT|IDPASSKEY" "$OUT/app.log"'
stop_app
exit $FAIL
