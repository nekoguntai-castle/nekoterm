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
mkdir -p "$OUT"; rm -f "$OUT"/*.png "$OUT"/*.xwd "$OUT/known_hosts"
E2E_KEEP_SHELL=1 E2E_ENSURE_ONCE=1
. "$ROOT/scripts/lib-e2e.sh"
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
unset SSH_AUTH_SOCK
# A throwaway data directory: the app opens its store at startup and must never touch the real user data.
rm -rf "$OUT/data"; export NEKOTERM_DATA_DIR=${NEKOTERM_DATA_DIR_OVERRIDE:-$OUT/data}
"$BIN" ssh fixture >"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 200); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.05; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" 0 15; sleep 0.25
$XI move $((WX+500)) $((WY+300))
shot 1-unknown-host-key
sleep 1.25  # YesNoKeys quiet period (1.0s)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key y
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 2-password-prompt
$XI type 'secret-pw'; sleep 0.3
shot 2b-password-typed-masked
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
$XI type 'echo E2E-$((6*7)); hostname; stty size'; $XI key Return; sleep 0.6
shot 3-connected
check "host key recorded in the private known_hosts" "grep -q \"^\\[127.0.0.1\\]:$PORT_MODERN ssh-\" '$OUT/known_hosts'"
check "no password in the app log" "! grep -q secret-pw '$OUT/app.log'"
# Kill the server side session: the tab must stay, with the reconnect banner.
END_EV=$(log_count "E2E_EVENT ssh_state=ended")
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
wait_log_gt "E2E_EVENT ssh_state=ended" "$END_EV" 15; sleep 0.25
shot 4-disconnected
sleep 1.25  # LetterGate quiet period (1.0s)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 5-reconnect-password-prompt
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type 'secret-pw'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
$XI type 'echo RECONNECTED-$((7*6))'; $XI key Return; sleep 0.6
shot 6-reconnected
# A split shares the connection. When it drops, both panes go; one Reconnect and one password bring both back.
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI key ctrl+shift+d
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
END_EV=$(log_count "E2E_EVENT ssh_state=ended")
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
wait_log_gt "E2E_EVENT ssh_state=ended" $((END_EV + 1)) 15; sleep 0.25
shot 6b-split-both-dropped
sleep 1.25  # LetterGate quiet period (1.0s)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password"); CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI key alt+r
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
$XI type 'secret-pw'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" $((CONN_EV + 1)) 15
check "one Reconnect brought both panes of the split back" '[ "$(log_count "E2E_EVENT ssh_state=connected")" -eq $((CONN_EV + 2)) ]'
check "with one password question" '[ "$(log_count "E2E_EVENT ssh_prompt kind=password")" -eq $((PW_EV + 1)) ]'
sleep 0.35; shot 6c-split-both-back
CLS_EV=$(log_count "E2E_EVENT ssh_state=closed")
$XI type 'exit'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=closed" "$CLS_EV" 15; sleep 0.35
# Quick connect to a second host spec.
$XI key ctrl+shift+g; sleep 0.7
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.3
shot 7-quick-connect
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type 'secret-pw'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
END_EV=$(log_count "E2E_EVENT ssh_state=ended")
$XI type 'echo SECOND-TAB; exit 3'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=ended" "$END_EV" 15; sleep 0.25
shot 8-second-tab-nonzero-exit-stays
$XI key ctrl+shift+w; sleep 0.8
# Quick connect with no user name anywhere (no user@, none in ssh_config for this host): the tab asks "User name for
# ..." after the host key (already trusted here) and before the password. The typed name logs in; look at
# 8b-user-name-question and 8c-password-after-user-name.
UN0=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password for tester' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
$XI key ctrl+shift+g; sleep 0.7
$XI type "127.0.0.1:$PORT_MODERN"; sleep 0.3
USR_EV=$(log_count "E2E_EVENT ssh_prompt kind=username")
$XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=username" "$USR_EV" 15; sleep 0.25
shot 8b-user-name-question
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI type 'tester'; $XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 8c-password-after-user-name
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type 'secret-pw'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
UN1=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password for tester' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
check "a quick connect with no user name asked for it and logged in as the typed user" '[ "$UN1" -gt "$UN0" ]'
CLS_EV=$(log_count "E2E_EVENT ssh_state=closed")
$XI type 'exit'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=closed" "$CLS_EV" 15; sleep 0.25
# Keyboard-interactive: the server's own words are shown in a SERVER-labelled frame (look at
# 9-kbd-server-prompt and 11-kbd-second-round: yellow "SERVER ... asks" badge, "| " and "> " prefixes),
# unlike NekoTerm's own blue password dialog (2-password-prompt, 13-cancel-prompt).
sshd_log() { docker exec "$1" sh -c "grep -c 'Accepted keyboard-interactive' /tmp/sshd_2204.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
# A live session asks before its tab closes (the question starts on Close). Enter must reach the question,
# not the shell under it, so wait for the app's own line that a dialog opened (and for the one that it went).
close_live_tab() {
  local m; m=$(log_count "E2E_EVENT modals")
  $XI key ctrl+shift+w
  wait_log_gt "E2E_EVENT modals" "$m" 10; sleep 0.5
  m=$(log_count "E2E_EVENT modals")
  $XI key Return
  wait_log_gt "E2E_EVENT modals" "$m" 10; sleep 0.5
}
KBD0=$(sshd_log "$BASTION_CONTAINER"); MP0=$(sshd_log "$MP_CONTAINER")
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
$XI key ctrl+shift+g; sleep 0.7; $XI type "kbd"; $XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 1.4   # YesNoKeys quiet period (1.0s)
KBD_EV=$(log_count "E2E_EVENT ssh_prompt kind=kbd_interactive")
$XI key y
wait_log_gt "E2E_EVENT ssh_prompt kind=kbd_interactive" "$KBD_EV" 15; sleep 0.25
shot 9-kbd-server-prompt
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type 'secret-pw'; sleep 0.25; shot 9b-kbd-typed-masked; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
$XI type 'echo KBD-TAB-$((5*5))'; $XI key Return; sleep 0.6
shot 10-kbd-connected
check "keyboard-interactive login succeeded on the server" "[ \"\$(sshd_log $BASTION_CONTAINER)\" -gt \"$KBD0\" ]"
close_live_tab
# Two rounds (password, then a verification code).
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
$XI key ctrl+shift+g; sleep 0.7; $XI type "kbdmulti"; $XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 1.4   # YesNoKeys quiet period (1.0s)
KBD_EV=$(log_count "E2E_EVENT ssh_prompt kind=kbd_interactive")
$XI key y
wait_log_gt "E2E_EVENT ssh_prompt kind=kbd_interactive" "$KBD_EV" 15; sleep 0.25
KBD_EV2=$(log_count "E2E_EVENT ssh_prompt kind=kbd_interactive")
$XI type 'secret-pw'; $XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=kbd_interactive" "$KBD_EV2" 15; sleep 0.25
shot 11-kbd-second-round
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type '424242'; $XI key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
$XI type 'echo MULTI-TAB'; $XI key Return; sleep 0.6
shot 12-kbd-multi-connected
check "two-round keyboard-interactive login succeeded on the server" "[ \"\$(sshd_log $MP_CONTAINER)\" -gt \"$MP0\" ]"
close_live_tab
# Cancelling a prompt: Esc on NekoTerm's password dialog ends the attempt, sends nothing, and the tab offers a retry.
PW0=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key ctrl+shift+g; sleep 0.7; $XI type "fixture"; $XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 13-cancel-prompt
# While the prompt is up, Ctrl+Shift+G must not open the quick-connect bar and typing goes to the prompt.
$XI key ctrl+shift+g; sleep 0.3; $XI type 'abc'; sleep 0.3
shot 13b-prompt-owns-the-keyboard
FAIL_EV=$(log_count "E2E_EVENT ssh_state=failed")
$XI key Escape
wait_log_gt "E2E_EVENT ssh_state=failed" "$FAIL_EV" 15; sleep 0.25
shot 14-prompt-cancelled
PW1=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n')
check "cancelling the password prompt logged nothing in" "[ \"$PW1\" = \"$PW0\" ]"
sleep 1.25  # LetterGate quiet period (1.0s)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key Return   # retry: the prompt is back
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 15-retry-after-cancel
FAIL_EV=$(log_count "E2E_EVENT ssh_state=failed")
$XI key Escape
wait_log_gt "E2E_EVENT ssh_state=failed" "$FAIL_EV" 15; sleep 0.25
$XI key ctrl+shift+w; sleep 0.8
$XI type 'exit'; $XI key Return
for _ in $(seq 200); do kill -0 $APP 2>/dev/null || break; sleep 0.05; done
if kill -0 $APP 2>/dev/null; then echo "FAIL: app still running after the last tab exited cleanly"; FAIL=1; kill $APP; fi
wait $APP 2>/dev/null; echo "app exit status: $?"
check "no password in the app log (end)" "! grep -q secret-pw '$OUT/app.log'"
exit $FAIL
