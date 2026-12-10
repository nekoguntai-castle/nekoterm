#!/bin/bash
# X11 forwarding end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a THROWAWAY
# data directory and the SSH fixture (its sshd has X11Forwarding yes, xauth and xdpyinfo).
#
#   scripts/e2e-x11.sh [output-dir]      (default: target/e2e-x11)
#
# The app's own display is a local Xvfb, which is also the display that gets forwarded.
# Scenarios:
# The user's ssh_config has `ForwardX11 yes` and `ForwardX11Trusted yes` for every host: the bookmark's own
# setting alone decides.
# The consent logic is asserted with signals, not shots: the app logs "x11 trust question shown" each
# time the dialog opens ("x11 trusted answered from the remembered list" when it was not needed), and the
# number of remembered-host records is read from the throwaway database.
#   1. A restricted bookmark connects without a question (no dialog, no record); `xdpyinfo` on the remote side
#      works through the forward and does not list XTEST; the chip shows and its popover is opened.
#   1b. An Off bookmark forwards nothing although ssh_config says yes: remote DISPLAY unset, no dialog.
#   1c. A session that ends with status 1 while a remote X client holds a connection open: the client
#      loses its connection (forwarding never outlives what the user can see and stop).
#   2. A trusted bookmark asks before its first use (dialog shown, starts on Cancel; Tab, Return picks
#      "Use restricted this time"): restricted (no XTEST), nothing remembered, and a second connection
#      asks AGAIN.
#   3. "Allow trusted for this host" (Tab, Tab, Return): XTEST is listed, the chip is in the attention colour,
#      and the record count goes up by one.
#   4. Connecting again does not ask (no dialog, count unchanged, answered from the remembered list).
#   5. "Stop forwarding for this session" (chip, then its button): the next remote X client fails.
#   6. A host key that does not match a record (here: a record edited by hand, so its tag is wrong) is asked again.
#   7. With no local display (NEKOTERM_TEST_NO_X11_DISPLAY=1) nothing is forwarded, the session still connects,
#      and the chip says why.
# Needs the SSH fixture, Xvfb, xdpyinfo. The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-x11}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" NEKOTERM_SEED_X11=1 \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
  ForwardX11 yes
  ForwardX11Trusted yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK XAUTHORITY
MASTER="correct horse battery staple"
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
cleanup() { kill ${POKER:-0} ${APP:-0} $XVFB 2>/dev/null; bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1; }
trap cleanup EXIT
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
until_ok() { for _ in $(seq $(( ${2:-20} * 5 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
run() { $XI seq type "$1" key Return sleep "${2:-0.3}"; }
# What the remote side wrote into its /tmp (the login user's own files).
remote() { docker exec "$BASTION_CONTAINER" sh -c "cat /tmp/$1 2>/dev/null" | tr -d '\r\n'; }
# How many trusted-host records the settings hold (the app may be running: the database is read only).
stored() {
  python3 -I -c '
import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "/nekoterm.db?mode=ro", uri=True)
r = c.execute("select value from settings where key = ?", ("ui.trusted_x11_hosts",)).fetchone()
print(r[0].count("SHA256:") if r else 0)' "$DATA" 2>/dev/null || echo 0
}
# How many times the trust dialog opened, and how many times a trusted question was answered from the list
# (the app log is appended to by every start, so callers compare before and after).
count_log() { local n; n=$(grep -c "$1" "$OUT/app.log" 2>/dev/null); echo "${n:-0}"; }
shown() { count_log "x11 trust question shown"; }
from_list() { count_log "x11 trusted answered from the remembered list"; }
start_app() {
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  sleep 1.2
  $XI move $((WX+600)) $((WY+300))
}
stop_app() { kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null; kill "$POKER" 2>/dev/null; sleep 0.15; }
# Open a bookmark from the sidebar by name.
pick() { $XI seq key ctrl+shift+l sleep 0.3 type "$1" sleep 0.4 key Down sleep 0.3 key Return sleep "${2:-0.4}"; }
# In the remote shell: write the X facts of this session to /tmp/<tag>.* on the remote side.
facts() {
  run "xdpyinfo >/tmp/$1.info 2>/dev/null; echo \$? >/tmp/$1.rc; grep -c XTEST /tmp/$1.info >/tmp/$1.xtest; echo \${DISPLAY:-none} >/tmp/$1.disp" 0.2
  until_ok '[ -n "$(remote "'"$1"'.rc")" ] && [ -n "$(remote "'"$1"'.disp")" ]' 15
}

start_app

# --- 1. restricted: no question, the forward works, restricted authorization hides XTEST
A0=$(accepted)
pick Xrestricted 1.5
shot x01-unlock
$XI seq type "$MASTER" key Return sleep 3.0
key y 0.3
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
shot x02-restricted-connected
facts r1
check "restricted: xdpyinfo on the remote side works through the forward (rc=$(remote r1.rc))" '[ "$(remote r1.rc)" = 0 ]'
check "restricted: the remote DISPLAY is set ($(remote r1.disp))" '[ "$(remote r1.disp)" != none ]'
check "restricted: XTEST is not listed (the authorization is untrusted; count=$(remote r1.xtest))" '[ "$(remote r1.xtest)" = 0 ]'
# Three idle X connections that never send a setup: they show as open channels, then are refused.
PORT_RE='d=${DISPLAY#*:}; d=${d%%.*}; P=$((6000+d))'
run "$PORT_RE; for i in 1 2 3; do (sleep 2 | socat - TCP:127.0.0.1:\$P >/dev/null 2>&1 &); done" 0.6
sleep 0.4
# the chip, bottom right of the pane: click it to open the popover
$XI click $((WX+940)) $((WY+620)); sleep 0.6
shot x03-chip-popover-open-channels
sleep 3.0
shot x04-popover-after-refusals
check "restricted: no trust dialog was opened (shown=$(shown))" '[ "$(shown)" = 0 ]'
check "restricted: nothing was remembered (records=$(stored))" '[ "$(stored)" = 0 ]'

# --- 1b. an Off bookmark forwards nothing although ssh_config says ForwardX11 yes for every host
A0=$(accepted)
pick Xoff 0.3
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
facts o1
check "off bookmark: the shell works (disp=$(remote o1.disp))" '[ -n "$(remote o1.disp)" ]'
check "off bookmark: nothing forwarded whatever ssh_config says (DISPLAY is $(remote o1.disp))" '[ "$(remote o1.disp)" = none ]'
check "off bookmark: the remote X client fails (rc=$(remote o1.rc))" '[ "$(remote o1.rc)" != 0 ]'
check "off bookmark: no trust dialog (shown=$(shown))" '[ "$(shown)" = 0 ]'
shot x04b-off-bookmark

# --- 1c. a session that ends with status 1 takes its X connections with it
docker exec -i "$BASTION_CONTAINER" sh -c 'rm -f /tmp/hold.lost /tmp/hold.up; cat >/tmp/hold.sh; chmod 644 /tmp/hold.sh' <<'HOLD'
# An authenticated X connection that stays open until the other end closes it.
echo up >/tmp/hold.up
c=$(xauth list "$DISPLAY" | awk '{print $3}' | head -1)
e=$(echo "$c" | sed 's/../\\x&/g')
d=${DISPLAY#*:}; d=${d%%.*}
# (A process substitution, not a pipe: a pipe would wait for the sleep after socat has ended.)
socat - TCP:127.0.0.1:$((6000+d)) < <(printf "l\0\x0b\0\0\0\x12\0\x10\0\0\0MIT-MAGIC-COOKIE-1\0\0$e"; sleep 120) >/dev/null 2>&1
echo lost >/tmp/hold.lost
HOLD
A0=$(accepted)
pick Xrestricted 0.3
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
run "setsid bash /tmp/hold.sh >/dev/null 2>&1 &" 0.3
until_ok '[ "$(remote hold.up)" = up ]' 10; sleep 0.6
check "the remote X client script started" '[ "$(remote hold.up)" = up ]'
check "an X client holds its connection while the session runs (not lost yet)" '[ -z "$(remote hold.lost)" ]'
run "exit 1" 0.3
until_ok '[ "$(remote hold.lost)" = lost ]' 15; sleep 0.2
shot x04c-session-ended-status-1
check "session ended with status 1: the remote X client lost its connection (forwarding was halted)" '[ "$(remote hold.lost)" = lost ]'

# --- 2. trusted, first use: the question; "restricted this time"
S0=$(shown); R0=$(stored)
pick Xtrusted 0.3
until_ok '[ "$(shown)" = $((S0 + 1)) ]' 15; sleep 0.3
shot x05-trusted-question
check "trusted, first use: the dialog was shown (shown $S0 -> $(shown))" '[ "$(shown)" = $((S0 + 1)) ]'
sleep 2.0   # wait past UNATTENDED_TAB_GRACE (1500 ms) so Tab is not swallowed
A0=$(accepted)
$XI seq key Tab sleep 0.3 key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
shot x06-restricted-this-time
check "'restricted this time' is not remembered (records $R0 -> $(stored))" '[ "$(stored)" = "$R0" ]'
facts t1
check "trusted bookmark, answered 'restricted this time': forward works (rc=$(remote t1.rc))" '[ "$(remote t1.rc)" = 0 ]'
check "...and it is restricted: no XTEST (count=$(remote t1.xtest))" '[ "$(remote t1.xtest)" = 0 ]'
$XI click $((WX+940)) $((WY+620)); sleep 0.6
shot x07-popover-restricted-this-time
$XI click $((WX+940)) $((WY+620)); sleep 0.3

# --- 3. trusted again: asks again (the answer was for one connection); allow for the host
S1=$(shown)
pick Xtrusted 0.3
until_ok '[ "$(shown)" = $((S1 + 1)) ]' 15; sleep 0.3
shot x08-asked-again
check "after 'restricted this time' the same host asks AGAIN (shown $S1 -> $(shown))" '[ "$(shown)" = $((S1 + 1)) ]'
check "...and still nothing is remembered (records $(stored))" '[ "$(stored)" = "$R0" ]'
sleep 2.0   # wait past UNATTENDED_TAB_GRACE (1500 ms)
$XI seq key Tab sleep 0.3 key Tab sleep 0.3
shot x09-allow-focused
A0=$(accepted)
$XI key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
facts t2
check "allowed: trusted forward works (rc=$(remote t2.rc))" '[ "$(remote t2.rc)" = 0 ]'
check "...and it is trusted: XTEST is listed (count=$(remote t2.xtest))" '[ "$(remote t2.xtest)" -ge 1 ]'
$XI click $((WX+940)) $((WY+620)); sleep 0.6
shot x10-trusted-chip-and-popover
until_ok '[ "$(stored)" = $((R0 + 1)) ]' 10
check "allow: exactly one record was added (records $R0 -> $(stored))" '[ "$(stored)" = $((R0 + 1)) ]'

# --- 5. stop forwarding in this trusted pane: the next remote X client fails
# (the popover is open: its button is above the chip)
shot x11-before-stop
$XI click $((WX+760)) $((WY+575)); sleep 0.8
shot x12-after-stop
facts t3
check "after 'Stop forwarding' the next X client fails (rc=$(remote t3.rc))" '[ "$(remote t3.rc)" != 0 ]'
check "the shell still works after the stop" '[ "$(remote t3.disp)" != "" ]'

# --- 4. remembered: a new trusted connection does not ask
S2=$(shown); L2=$(from_list); R2=$(stored); A0=$(accepted)
pick Xtrusted 0.3
until_ok '[ "$(from_list)" = $((L2 + 1)) ] && [ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
shot x13-no-question-second-time
check "remembered: no dialog (shown $S2 -> $(shown))" '[ "$(shown)" = "$S2" ]'
check "remembered: answered from the list (from_list $L2 -> $(from_list))" '[ "$(from_list)" = $((L2 + 1)) ]'
check "remembered: the record count is unchanged ($R2 -> $(stored))" '[ "$(stored)" = "$R2" ]'
facts t4
check "remembered: connected without a question, trusted (XTEST count=$(remote t4.xtest))" '[ "$(remote t4.rc)" = 0 ] && [ "$(remote t4.xtest)" -ge 1 ]'

# --- 6. a different host key is asked about again
stop_app
cp "$OUT/known_hosts" "$OUT/known_hosts.good"
: > "$OUT/known_hosts"
start_app
S3=$(shown); A0=$(accepted)
pick Xtrusted 1.5
$XI seq type "$MASTER" key Return sleep 3.0
key y 0.3
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
shot x14-new-known-hosts-still-same-key
# Same host key (we only forgot the known_hosts line): the remembered answer applies.
check "same host key after a restart: no dialog (shown $S3 -> $(shown))" '[ "$(shown)" = "$S3" ]'
facts t5
check "same host key: remembered decision still applies (trusted XTEST=$(remote t5.xtest))" '[ "$(remote t5.xtest)" -ge 1 ]'
stop_app
# Edit the stored record's key text: it no longer matches this host's key, and its tag no longer matches
# what this profile writes (also what a record added by hand looks like). It must not be honoured.
python3 -I -c '
import sqlite3, sys
c = sqlite3.connect(sys.argv[1] + "/nekoterm.db")
c.execute("update settings set value = replace(value, ?, ?) where key = ?", ("SHA256:", "SHA256:x", "ui.trusted_x11_hosts"))
c.commit()' "$DATA"
start_app
S4=$(shown)
pick Xtrusted 1.5
$XI seq type "$MASTER" key Return
until_ok '[ "$(shown)" = $((S4 + 1)) ]' 15; sleep 0.3
shot x15-different-key-asks-again
check "a record that does not match is not honoured: the dialog was shown (shown $S4 -> $(shown))" '[ "$(shown)" = $((S4 + 1)) ]'
sleep 1.0   # wait past DANGER_GRACE (500 ms) so Return activates Cancel
key Return 0.8   # starts on Cancel: Return cancels the connection
shot x16-cancelled
check "cancelling the question ends the attempt: no trusted forward (the app is still alive)" 'alive'
stop_app

# --- 7. no local display: nothing is forwarded, the session connects, the chip says why
NEKOTERM_TEST_NO_X11_DISPLAY=1 start_app
A0=$(accepted)
pick Xrestricted 1.5
$XI seq type "$MASTER" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.4
shot x17-no-display
facts n1
check "no display: the shell connected (a file was written: disp=$(remote n1.disp))" '[ -n "$(remote n1.disp)" ]'
check "no display: nothing was forwarded (remote DISPLAY is $(remote n1.disp))" '[ "$(remote n1.disp)" = none ]'
check "no display: the remote X client fails (rc=$(remote n1.rc))" '[ "$(remote n1.rc)" != 0 ]'
$XI click $((WX+900)) $((WY+620)); sleep 0.6
shot x18-no-display-popover
check "the app did not crash" '! grep -aiq "panicked" "$OUT/app.log"'
check "no password in the app log" '! grep -aq "$PASSWORD" "$OUT/app.log"'
stop_app

[ "$FAIL" = 0 ] && echo "ALL OK" || { echo "FAILURES"; exit 1; }
