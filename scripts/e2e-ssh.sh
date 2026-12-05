#!/bin/bash
# GUI end-to-end test for SSH tabs, headless (Xvfb + lavapipe) against the docker fixture.
#
#   scripts/e2e-ssh.sh [output-dir]      (default: target/e2e-ssh)
#
# Drives `nekoterm ssh fixture` with synthetic keyboard input: unknown-host-key
# prompt, password prompt (masked), a command, a killed server session
# ("disconnected, press Enter to reconnect"), reconnect, quick connect with
# Ctrl+Shift+G, and a clean `exit`. Screenshots land in the output directory and
# must be looked at by eye; the script itself asserts known_hosts content and the
# app's exit status. Uses a private ssh_config / known_hosts (env overrides) and
# no agent, so nothing under the real ~/.ssh is read or written by the fixture
# login (IdentitiesOnly with no IdentityFile means no key files are tried).
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-ssh}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
mkdir -p "$OUT"; rm -f "$OUT"/*.png "$OUT"/*.xwd "$OUT/known_hosts"
# e2e-ssh.sh also tests keyboard-interactive (PORT_KBD) and multi-prompt (PORT_KBD_MULTI / MP_CONTAINER),
# so it needs the full SSH fixture even when CI sets NEKOTERM_FIXTURE_MODERN_ONLY=1.
eval "$(NEKOTERM_FIXTURE_MODERN_ONLY=0 bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host fixture
  HostName 127.0.0.1
  Port $PORT_MODERN
  User tester
Host kbd
  HostName 127.0.0.1
  Port $PORT_KBD
  User tester
  PreferredAuthentications keyboard-interactive
Host kbdmulti
  HostName 127.0.0.1
  Port $PORT_KBD_MULTI
  User tester
  PreferredAuthentications keyboard-interactive
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
  ServerAliveInterval 5
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
# A throwaway data directory: the app opens its store at startup and must never touch the real user data.
rm -rf "$OUT/data"; export NEKOTERM_DATA_DIR=${NEKOTERM_DATA_DIR_OVERRIDE:-$OUT/data}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
"$BIN" ssh fixture >"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 100); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
. "$ROOT/scripts/lib-shot.sh"
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
sleep 2.5
$XI move $((WX+500)) $((WY+300))
shot 1-unknown-host-key
sleep 1.5; $XI key y; sleep 1.5
shot 2-password-prompt
$XI type 'secret-pw'; sleep 0.4
shot 2b-password-typed-masked
$XI key Return; sleep 3
$XI type 'echo E2E-$((6*7)); hostname; stty size'; $XI key Return; sleep 1
shot 3-connected
check "host key recorded in the private known_hosts" "grep -q \"^\\[127.0.0.1\\]:$PORT_MODERN ssh-\" '$OUT/known_hosts'"
check "no password in the app log" "! grep -q secret-pw '$OUT/app.log'"
# Kill the server side session: the tab must stay, with the reconnect banner.
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
sleep 3
shot 4-disconnected
$XI key Return; sleep 3
shot 5-reconnect-password-prompt
$XI type 'secret-pw'; $XI key Return; sleep 3
$XI type 'echo RECONNECTED-$((7*6))'; $XI key Return; sleep 1
shot 6-reconnected
# Quick connect to a second host spec.
$XI key ctrl+shift+g; sleep 0.7
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.5
shot 7-quick-connect
$XI key Return; sleep 2.5
$XI type 'secret-pw'; $XI key Return; sleep 3
$XI type 'echo SECOND-TAB; exit 3'; $XI key Return; sleep 2
shot 8-second-tab-nonzero-exit-stays
$XI key ctrl+shift+w; sleep 1
# Quick connect with no user name anywhere (no user@, none in ssh_config for this host): the tab asks "User name for
# ..." after the host key (already trusted here) and before the password. The typed name logs in; look at
# 8b-user-name-question and 8c-password-after-user-name.
UN0=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password for tester' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
$XI key ctrl+shift+g; sleep 0.7
$XI type "127.0.0.1:$PORT_MODERN"; sleep 0.5
$XI key Return; sleep 2.5
shot 8b-user-name-question
$XI type 'tester'; $XI key Return; sleep 2.5
shot 8c-password-after-user-name
$XI type 'secret-pw'; $XI key Return; sleep 3
UN1=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password for tester' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
check "a quick connect with no user name asked for it and logged in as the typed user" '[ "$UN1" -gt "$UN0" ]'
$XI type 'exit'; $XI key Return; sleep 1.5
# Keyboard-interactive: the server's own words are shown in a SERVER-labelled frame (look at
# 9-kbd-server-prompt and 11-kbd-second-round: yellow "SERVER ... asks" badge, "| " and "> " prefixes),
# unlike NekoTerm's own blue password dialog (2-password-prompt, 13-cancel-prompt).
sshd_log() { docker exec "$1" sh -c "grep -c 'Accepted keyboard-interactive' /tmp/sshd_2204.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
KBD0=$(sshd_log "$BASTION_CONTAINER"); MP0=$(sshd_log "$MP_CONTAINER")
$XI key ctrl+shift+g; sleep 0.7; $XI type "kbd"; $XI key Return; sleep 2.5
sleep 1.5; $XI key y; sleep 2.5
shot 9-kbd-server-prompt
$XI type 'secret-pw'; sleep 0.3; shot 9b-kbd-typed-masked; $XI key Return; sleep 3
$XI type 'echo KBD-TAB-$((5*5))'; $XI key Return; sleep 1
shot 10-kbd-connected
check "keyboard-interactive login succeeded on the server" "[ \"\$(sshd_log $BASTION_CONTAINER)\" -gt \"$KBD0\" ]"
$XI key ctrl+shift+w; sleep 0.8
$XI key Return; sleep 0.8   # a live session asks before its tab closes; the question starts on Close
# Two rounds (password, then a verification code).
$XI key ctrl+shift+g; sleep 0.7; $XI type "kbdmulti"; $XI key Return; sleep 2.5
sleep 1.5; $XI key y; sleep 2.5
$XI type 'secret-pw'; $XI key Return; sleep 2.5
shot 11-kbd-second-round
$XI type '424242'; $XI key Return; sleep 3
$XI type 'echo MULTI-TAB'; $XI key Return; sleep 1
shot 12-kbd-multi-connected
check "two-round keyboard-interactive login succeeded on the server" "[ \"\$(sshd_log $MP_CONTAINER)\" -gt \"$MP0\" ]"
$XI key ctrl+shift+w; sleep 0.8
$XI key Return; sleep 0.8
# Cancelling a prompt: Esc on NekoTerm's password dialog ends the attempt, sends nothing, and the tab offers a retry.
PW0=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
$XI key ctrl+shift+g; sleep 0.7; $XI type "fixture"; $XI key Return; sleep 2.5
shot 13-cancel-prompt
# While the prompt is up, Ctrl+Shift+G must not open the quick-connect bar and typing goes to the prompt.
$XI key ctrl+shift+g; sleep 0.5; $XI type 'abc'; sleep 0.4
shot 13b-prompt-owns-the-keyboard
$XI key Escape; sleep 1.5
shot 14-prompt-cancelled
PW1=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
check "cancelling the password prompt logged nothing in" "[ \"$PW1\" = \"$PW0\" ]"
$XI key Return; sleep 2.5   # retry: the prompt is back
shot 15-retry-after-cancel
$XI key Escape; sleep 1
$XI key ctrl+shift+w; sleep 1
$XI type 'exit'; $XI key Return
for _ in $(seq 50); do kill -0 $APP 2>/dev/null || break; sleep 0.2; done
if kill -0 $APP 2>/dev/null; then echo "FAIL: app still running after the last tab exited cleanly"; FAIL=1; kill $APP; fi
wait $APP 2>/dev/null; echo "app exit status: $?"
check "no password in the app log (end)" "! grep -q secret-pw '$OUT/app.log'"
exit $FAIL
