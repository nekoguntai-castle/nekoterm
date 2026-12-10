#!/bin/bash
# Keyboard-ownership regression test (see crates/nekoterm/src/ui/focus.rs), headless
# (Xvfb + lavapipe) with synthetic XTest input and a THROWAWAY data directory.
#
#   scripts/e2e-focus.sh [output-dir]      (default: target/e2e-focus)
#
# Scenarios (each fails on the code before the focus rework):
#   1. A tab that ends while Settings is open must not crash the app on the next key press
#      ("cannot update Root while it is already being updated"), and the key must not reach a shell.
#   2. Keys typed while Settings, the command palette or a confirmation are open over a live
#      shell never appear in the shell.
#   3. An SSH prompt that arrives in a background tab does not take the keyboard: what is typed
#      afterwards goes to the shell of the tab in front. The background tab shows a marker.
#   4. A prompt arriving while Settings is open does not take the dialog's keyboard either.
#   5. Closing the tab in front while a dialog is open keeps the dialog usable (no crash).
#   6. An in-tab prompt is not modal for the rest of the window: after a click on the sidebar search the
#      typed text goes into the search box, never into the prompt; Esc hands the keyboard back to it.
#   7. True modals stay modal under that rule: rapid tab switching with a prompt arriving in a background
#      tab, and stacked dialogs with a tab ending and the window deactivated underneath.
#   8. After keyboard use of the sidebar, a click on the terminal gives it the keyboard.
#   9. A new host key is a Yes / No question: Esc on the way (closing the quick-connect bar over it) and another key
#      do not decide it, N refuses; Ctrl+Shift+G opens the quick-connect bar over a prompt like over any other layer.
#  10. A prompt that arrives while the keyboard is in the sidebar search shows that it is waiting (dimmed, with
#      a hint); the Esc that brings the keyboard back to it does not refuse the host key.
# Needs the SSH fixture (scenarios 3, 4, 6, 7, 9 and 10). The shots must be looked at by eye.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-focus}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$OUT/data" SHELL=/bin/bash O="$OUT"
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
. "$ROOT/scripts/lib-shot.sh"
key() { $XI key "$1"; sleep "${2:-0.25}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
log_count() { local n; n=$(grep -acF -- "$1" "$OUT/app.log" 2>/dev/null); echo "${n:-0}"; }
wait_log_gt() {
  local pat=$1 prev=${2:-0} secs=${3:-20}
  for _ in $(seq $(( secs * 20 ))); do
    [ "$(log_count "$pat")" -gt "$prev" ] && return 0
    sleep 0.05
  done
  return 1
}
wait_file() {
  local path=$1 secs=${2:-15}
  for _ in $(seq $(( secs * 20 ))); do
    [ -e "$path" ] && return 0
    sleep 0.05
  done
  return 1
}

R0=$(log_count "E2E_READY window")
"$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 300); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.05; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
if wait_log_gt "E2E_READY window" "$R0" 10; then sleep 0.2; else sleep 1.0; fi
$XI move $((WX+600)) $((WY+300))

# Tab 1: a shell that echoes what it receives, line by line, into a file.
$XI type "tee \$O/leak1.txt"; key Return 0.4

# --- 1 + 5: a second tab ends while Settings is open over it
rm -f "$OUT/rel1" "$OUT/exited1"
key ctrl+shift+t 1.0
$XI type "while [ ! -f \"\$O/rel1\" ]; do sleep 0.05; done; touch \"\$O/exited1\"; exit"; key Return 0.3
key ctrl+comma 0.8
shot 01-settings-open
touch "$OUT/rel1"
wait_file "$OUT/exited1" 10; sleep 0.4
shot 02-after-tab2-exit
$XI type "zxcvb"; sleep 0.5
check "app alive after a key was typed while Settings was open and the other tab ended" alive
check "no re-entrancy panic in the log" '! grep -q "while it is already being updated" "$OUT/app.log"'
key Escape 0.3   # the typed letters sit in the search field: the first Escape clears it, the second closes Settings
key Escape 0.6
shot 03-settings-closed
key Return 0.5
check "keys typed into Settings did not reach the shell under it" '! grep -q "zxcvb" "$OUT/leak1.txt"'
shot 04-back-in-shell

# --- 2: palette and confirmation also own the keyboard
key ctrl+shift+p 0.6
$XI type "mnbvc"; sleep 0.4
shot 05-palette
key Escape 0.4
key Return 0.5
check "keys typed into the command palette did not reach the shell" '! grep -q "mnbvc" "$OUT/leak1.txt"'
# typing in the shell still works after all the dialogs
$XI type "echo back-in-shell"; key Return 0.4
$XI type "kjhgf"; key Return 0.5
check "the shell receives keys again once the dialogs are closed" 'grep -q "kjhgf" "$OUT/leak1.txt"'
key ctrl+d 0.5

# --- 3: an SSH prompt arriving in a background tab
$XI type "tee \$O/bg.txt"; key Return 0.3
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
key ctrl+shift+g 0.6
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25
key Return 0.0
key ctrl+shift+Tab 0.0         # to the other tab right away, before the host-key prompt arrives
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 0.25
shot 06-prompt-in-background-tab
$XI type "background-ok"; key Return 0.4
key ctrl+d 0.5
check "a prompt in a background tab did not take the keyboard from the shell in front" 'grep -q "background-ok" "$OUT/bg.txt" 2>/dev/null'
key ctrl+Tab 1.2   # the quiet period of the question restarts when its tab comes to the front (1.0s QuietGate)
shot 07-prompt-after-switching-to-its-tab
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
key y 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type "$PASSWORD"; key Return 0.0
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
shot 08-connected
$XI type "echo CONNECTED-$((6*7))"; key Return 0.6
shot 09-connected-shell

# --- 4: a prompt arrives while Settings is open
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
key ctrl+shift+g 0.6
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25
key Return 0.0
key ctrl+comma 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 0.25
shot 10-settings-over-prompt
$XI type "q"; sleep 0.5
check "app alive after a key typed over a dialog while a prompt arrived" alive
key Escape 0.3   # clears the "q" typed into the search field
key Escape 1.3   # closing Settings returns focus -> YesNoKeys restarts quiet period (1.0s)
shot 11-prompt-after-settings-closed
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
key y 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 12-after-yes
key Escape 0.4

# --- 5: close the tab in front while a confirmation is open
key ctrl+shift+t 0.8
$XI type "sleep 600"; key Return 0.4   # an idle shell would close without a question
key ctrl+shift+w 0.6
shot 13-confirm-or-closed
key Escape 0.4
check "app alive at the end" alive
# --- 6: an in-tab prompt is not modal for the rest of the window (ui/focus.rs rule 5). With a password
# prompt up in the active tab, a click on the sidebar search gives the search the keyboard: what is typed
# goes into the search box, and Enter does not send it to the server as a login attempt. Esc (back to the
# tab's content) hands the keyboard to the prompt again.
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
failed_logins() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Failed password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
key ctrl+shift+g 0.6
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25
key Return 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 14-password-prompt-in-the-active-tab
P_FAIL0=$(failed_logins); P_ACC0=$(accepted)
# The left panel has no switch bar (the icon rail replaced it): the search box is the first row under the tab bar.
$XI click $((WX+90)) $((WY+51)); sleep 0.4
$XI type "searchtext"; sleep 0.3
shot 15-typed-after-clicking-the-search-box
key Return 0.6
shot 16-enter-in-the-search-box
check "6: Enter in the sidebar search was not sent to the server as a password" '[ "$(failed_logins)" = "$P_FAIL0" ]'
key Escape 0.5
shot 17-escape-returns-to-the-tab
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI type "$PASSWORD"; key Return 0.0
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.35
shot 18-password-typed-into-the-prompt-again
check "6: after Esc the prompt has the keyboard again and the password logs in" '[ "$(accepted)" -gt "$P_ACC0" ]'
# Reconnect on a live tab asks first (it ends the running session); cancelling leaves the session alone.
docker exec "$BASTION_CONTAINER" sh -c "rm -f /home/*/f8-alive" >/dev/null 2>&1
key ctrl+shift+p 0.5; $XI type "reconnect this"; sleep 0.3; key Return 0.7
shot 18b-reconnect-asks-first
key Escape 0.5
$XI type "touch f8-alive"; key Return 0.8
check "6: reconnect on a live tab asked first, and cancelling left the session running" 'docker exec "$BASTION_CONTAINER" sh -c "ls /home/*/f8-alive" >/dev/null 2>&1'
key ctrl+d 0.6

# --- 7: rapid tab switching with a prompt arriving in a background tab, then stacked modals and a tab that
# ends underneath (the guarantees of true modals under the changed model). A fresh app, so the tab count is known.
kill $APP 2>/dev/null; wait $APP 2>/dev/null; kill $POKER 2>/dev/null; sleep 0.15
ensure_xvfb || exit 1
R0=$(log_count "E2E_READY window")
"$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 300); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.05; done
[ -z "$W" ] && { echo "no window"; tail -n 40 "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
if wait_log_gt "E2E_READY window" "$R0" 10; then sleep 0.2; else sleep 1.0; fi
$XI move $((WX+600)) $((WY+300))
$XI type "tee \$O/t1.txt"; key Return 0.5
key ctrl+shift+t 1.0
$XI type "tee \$O/t2.txt"; key Return 0.5
PR_EV=$(log_count "E2E_EVENT ssh_prompt kind=")
key ctrl+shift+g 0.6
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25
key Return 0.0
# 16 rapid switches from tab 3 end on tab 1 (16 mod 3 = 1 step forward) while the prompt arrives.
for i in $(seq 16); do $XI key ctrl+Tab; sleep 0.05; done
wait_log_gt "E2E_EVENT ssh_prompt kind=" "$PR_EV" 15; sleep 0.25
F7=$(failed_logins)
$XI type "rapidX"; key Return 0.5
shot 19-after-rapid-switching
check "7: after rapid switching with a prompt arriving, the keys went to the shell in front" 'grep -q rapidX "$OUT/t1.txt"'
check "7: and not to the other shell" '! grep -q rapidX "$OUT/t2.txt"'
check "7: nothing was sent to the server as a password by that" '[ "$(failed_logins)" = "$F7" ]'
check "7: alive" alive
RW=$(xwininfo -root | awk '/Window id/{print $4}')
rm -f "$OUT/rel7" "$OUT/exited7"
key ctrl+shift+t 1.0
$XI type "while [ ! -f \"\$O/rel7\" ]; do sleep 0.05; done; touch \"\$O/exited7\"; exit"; key Return 0.3
M0=$(log_count "E2E_EVENT modals")
key ctrl+shift+o 0.2
wait_log_gt "E2E_EVENT modals" "$M0" 10; sleep 0.5   # the editor is open
$XI type "edtitle"; sleep 0.3
M0=$(log_count "E2E_EVENT modals")
key Escape 0.2
wait_log_gt "E2E_EVENT modals" "$M0" 10; sleep 0.5   # the discard question is over it
shot 20-confirm-over-the-editor
$XI type "stk1"; sleep 0.25
touch "$OUT/rel7"
wait_file "$OUT/exited7" 10; sleep 0.4
$XI type "stk2"; sleep 0.25
$XI focus "$RW"; sleep 0.8
$XI type "stk3"; sleep 0.25
$XI focus "$W"; sleep 0.9
$XI type "stk4"; sleep 0.25
check "7: alive after a tab ended and the window was deactivated under stacked modals" alive
check "7: no re-entrancy panic" '! grep -q "already being updated\|panicked" "$OUT/app.log"'
M0=$(log_count "E2E_EVENT modals")
key Escape 0.2
wait_log_gt "E2E_EVENT modals" "$M0" 5; sleep 0.5
M0=$(log_count "E2E_EVENT modals")
key Escape 0.2
wait_log_gt "E2E_EVENT modals" "$M0" 5; sleep 0.5
# The discard question starts on Cancel: Tab to its button, then Enter. The app says when no dialog is left.
key Tab 0.5; key Return 0.3
for _ in $(seq 200); do
  [ "$(grep -a "E2E_EVENT modals n=" "$OUT/app.log" | tail -1)" = "E2E_EVENT modals n=0" ] && break
  sleep 0.05
done
sleep 0.5
shot 21-everything-closed
check "7: no key typed under the stacked dialogs reached a shell" '! grep -q "stk1\|stk2\|stk3\|stk4" "$OUT/t1.txt" "$OUT/t2.txt" "$OUT/leak1.txt" "$OUT/bg.txt" 2>/dev/null'

# --- 8: after the keyboard was used in the sidebar, the first click on the terminal gives it the keyboard
# (the terminal's mouse gate is not left at "sidebar" by keyboard use).
key ctrl+shift+t 1.3
$XI type "tee \$O/t8.txt"; key Return 0.5
key ctrl+shift+l 0.5
$XI type "abc"; sleep 0.4
$XI click $((WX+650)) $((WY+300)); sleep 0.5
$XI type "afterclick"; key Return 0.5
shot 22-click-terminal-after-typing-in-search
check "8: after typing in the sidebar search, a click on the terminal and typing reaches the shell" 'grep -q afterclick "$OUT/t8.txt"'
key ctrl+shift+e 0.4
key Down 0.3
$XI click $((WX+650)) $((WY+300)); sleep 0.5
$XI type "second"; key Return 0.5
check "8: after keyboard navigation in the list, a click on the terminal and typing reaches the shell" 'grep -q second "$OUT/t8.txt"'
check "8: alive" alive

# --- 9: the Esc that closes the bar or brings the keyboard back is not an answer to the host-key question (Esc on the
# question itself means No, but it never reaches it here). Another key does not decide; N refuses.
# Also: Ctrl+Shift+G works the same whichever non-modal layer has the keyboard (it did nothing over a prompt).
connections() { ss -Htnp state established "( dport = :$PORT_MODERN )" 2>/dev/null | grep -c "pid=$APP,"; }
known() { grep -q "^\[127.0.0.1\]:$PORT_MODERN ssh-" "$OUT/known_hosts" 2>/dev/null; }
rm -f "$OUT/known_hosts"
key ctrl+shift+t 1.0
$XI type "tee \$O/t9.txt"; key Return 0.5
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
key ctrl+shift+g 0.6; $XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25; key Return 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 0.25
shot 23-host-key-prompt
# Ctrl+Shift+G over a prompt opens the quick-connect bar like it does over the sidebar; what is typed goes into the
# bar, not into the prompt, and Esc closes only the bar.
key ctrl+shift+g 0.6
shot 24-quick-connect-over-a-prompt
$XI type "zzz"; sleep 0.3
shot 25-typed-into-the-quick-connect-bar-not-the-prompt
key Escape 1.25  # closing bar returns focus -> YesNoKeys restarts quiet period (1.0s)
shot 26-after-closing-the-bar-the-host-key-is-still-being-asked
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
key y 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 27-password-prompt-after-y
check "9: closing the bar over the prompt did not refuse the host key (it was trusted by the y that followed)" 'known'
check "9: nothing typed reached the local shell" '! grep -q "tester@\|zzz" "$OUT/t9.txt" 2>/dev/null'
FAIL_EV=$(log_count "E2E_EVENT ssh_state=failed")
key Escape 0.0
wait_log_gt "E2E_EVENT ssh_state=failed" "$FAIL_EV" 15; sleep 1.35  # render + LetterGate quiet period (1.0s)
# A new host is a Yes / No question: a key that is not Y, N, Enter or Esc does not decide it; N refuses.
rm -f "$OUT/known_hosts"
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
key Return 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 0.25
shot 28-retry-asks-the-host-key-again
$XI type "q"; sleep 0.35
shot 29-other-key-did-not-refuse
check "9: another key did not refuse the host key (the server connection is still waiting)" '[ "$(connections)" -ge 1 ]'
FAIL_EV=$(log_count "E2E_EVENT ssh_state=failed")
key n 0.0
wait_log_gt "E2E_EVENT ssh_state=failed" "$FAIL_EV" 15; sleep 0.25
shot 30-no-refuses
check "9: N refused it (nothing was recorded)" '! known'

# --- 10: a prompt that arrives while the keyboard is in the sidebar search says so, and the Esc that brings the
# keyboard back to it is not an answer.
rm -f "$OUT/known_hosts"
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
key ctrl+shift+g 0.6
$XI type "tester@127.0.0.1:$PORT_MODERN"; sleep 0.25
key Return 0.0
key ctrl+shift+l 0.1
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 0.25
shot 31-prompt-arrived-while-in-search-dimmed-with-a-hint
key Escape 1.25  # returning focus restarts YesNoKeys quiet period (1.0s)
shot 32-keyboard-back-on-the-prompt
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
key y 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot 33-password-prompt
check "10: the Esc that brought the keyboard back did not refuse the host key" 'known'
key Escape 0.5
check "alive at the end" alive

echo "focus e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
