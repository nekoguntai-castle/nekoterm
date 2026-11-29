#!/bin/bash
# Paths of the application shell that the other end-to-end scripts do not drive, headless
# (Xvfb + lavapipe), THROWAWAY data directory seeded by `cargo test seed_vault_bookmarks`.
#
#   scripts/e2e-paths.sh [output-dir]      (default: target/e2e-paths)
#
#   1. every Settings section (General, Terminal, Themes, Keybindings, Secrets)
#   2. keybinding capture: a free chord, a conflict (Replace / Keep old), a chord terminal programs
#      use (warning, Bind anyway), refusal to unbind Settings or the command palette
#   3. quick connect: history suggestions, "Save as bookmark" prefilled editor, Private (nothing in the history, no bookmark)
#   4. saved passwords: unlock, reveal (master password re-entered), change master password,
#      delete a saved password
#   5. a failed startup port forward is reported inside the tab
#   6. auto-lock: the vault locks once after the idle time, one toast, no repeat
#   6b. the first tab runs the stored default_shell
#   7. a temporary profile after the data file could not be opened: banner, in-memory vault
#   8. a bookmark whose host is an ssh_config alias: the editor shows what the config contributes, connecting uses it
#   9. one instance per profile: a second launch hands over (and an ssh target opens a tab in the running window)
#      and exits; a profile held by an instance that cannot be reached is refused, not opened
# Needs the SSH fixture. The shots must be looked at by eye; the checks are the facts the script can see.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-paths}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
# A port the forward bookmark cannot bind: this script keeps it busy.
FWD_PORT=$((20000 + RANDOM % 20000))
python3 -c "
import socket, time, sys
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', $FWD_PORT)); s.listen(1); time.sleep(900)" & BUSY=$!
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" NEKOTERM_SEED_FWD_PORT="$FWD_PORT" \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash
unset SSH_AUTH_SOCK
MASTER="correct horse battery staple"
NEWMASTER="another long passphrase 42"
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-} ${APP:-} ${XVFB:-} ${BUSY:-} ${HOLD:-} 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
shot() { xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
key() { $XI key "$1"; sleep "${2:-0.25}"; }
click() { $XI click $((WX+$1)) $((WY+$2)); sleep "${3:-0.6}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
until_ok() { for _ in $(seq $(( ${2:-15} * 5 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
connections() { ss -Htnp state established "( dport = :$PORT_MODERN )" 2>/dev/null | grep -c "pid=$APP,"; }
start_app() {
  ensure_xvfb || exit 1   # the server can die between two launches (the app then panics at start)
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  sleep 1.2
  $XI move $((WX+600)) $((WY+300))
}
stop_app() { kill $APP 2>/dev/null; wait $APP 2>/dev/null; kill $POKER 2>/dev/null; sleep 0.15; }

# --- 1. every Settings section (the search field and its row add 40 px above the section list and pane, so every click position inside Settings is 40 px lower than before)
start_app
key ctrl+comma 1.2
shot 01-settings-general
click 159 187; shot 02-settings-terminal
click 161 222; shot 03-settings-logging
click 161 257; shot 03b-settings-themes
click 173 292; shot 04-settings-keybindings
click 159 327; shot 05-settings-secrets
key Escape 0.8

# --- 2. keybinding capture
key ctrl+comma 1.0; click 173 257
click 762 179 0.4; shot 06-capturing
key ctrl+shift+w 0.6; shot 07-conflict
click 514 202; shot 08-kept-old-binding
click 762 179 0.4; key alt+x 0.6; shot 09-terminal-chord-warning
click 320 221; shot 10-bound-anyway
click 835 205; shot 11-reset-restores-default
$XI move $((WX+560)) $((WY+400)); $XI wheel down 6; sleep 0.6; shot 12-scrolled-to-settings-row
click 762 194 0.4; key BackSpace 0.8; shot 13-cannot-unbind-settings
$XI move $((WX+560)) $((WY+400)); $XI wheel down 6; sleep 0.6
click 762 230 0.4; key BackSpace 0.8; shot 14-cannot-unbind-palette
key Escape 0.8
shot 15-settings-closed

# --- 3. quick connect: history suggestions and "Save as bookmark"
key ctrl+shift+n 1.0
$XI type "tester@127.0.0.1:$PORT_MODERN"; key Return 2.0
shot 16-quick-connect-started
key ctrl+shift+w 1.0
key ctrl+shift+n 1.0
shot 17-quick-connect-suggestions
$XI type "tes"; sleep 0.5
shot 18-suggestions-filtered
click 925 51 1.2
shot 19-save-as-bookmark-prefilled-editor
key Escape 1.0
shot 20-editor-closed
key Escape 0.8
shot 21-editor-esc

# Private quick connect: a real login is made (the server sees it), and afterwards nothing was written: no
# history row, no connection row, no bookmark, no known_hosts line. The bar's controls are reached with
# Shift+Tab, which wraps inside the bar: from the address field the last two stops are the Private box and
# Connect, whatever sits before them. "localhost" is a name the earlier steps never trusted, so the host key
# is asked about (and trusted for the tab only).
dbq() { python3 -I -c "import sqlite3,sys; c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True); print(c.execute(sys.argv[2]).fetchone()[0])" "$DATA/nekoterm.db" "$1" 2>/dev/null || echo -1; }
sshd_logins() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
PRIV_TEXT="tester@localhost:$PORT_MODERN"
KH0=$(md5sum "$OUT/known_hosts" 2>/dev/null | cut -d' ' -f1)
L0=$(sshd_logins)
key ctrl+shift+n 1.0
$XI type "$PRIV_TEXT"; sleep 0.3
key shift+Tab 0.2; key shift+Tab 0.3
key space 0.4
shot 21b-private-ticked
key Tab 0.3; key Return 2.5
shot 21c-private-host-key-question
key y 2.5
$XI type "$PASSWORD"; key Return 0.5; until_ok '[ "$(sshd_logins)" -gt "$L0" ]' 10; sleep 1.0
shot 21d-private-tab-marker
check "3: the private quick connect really logged in (the server saw a new login)" '[ "$(sshd_logins)" -gt "$L0" ]'
check "3: no quick-connect history row for it" '[ "$(dbq "SELECT count(*) FROM history_quick_connect WHERE text='"'"'$PRIV_TEXT'"'"'")" = 0 ]'
check "3: no connection history row" '[ "$(dbq "SELECT count(*) FROM history_connections WHERE target LIKE '"'"'%localhost%'"'"'")" = 0 ]'
check "3: no bookmark for it" '[ "$(dbq "SELECT count(*) FROM bookmarks WHERE host='"'"'localhost'"'"'")" = 0 ]'
check "3: known_hosts is byte for byte what it was (the key was trusted for the tab only)" '[ "$(md5sum "$OUT/known_hosts" 2>/dev/null | cut -d" " -f1)" = "$KH0" ]'
# End the session from the shell: exit status 0 closes the tab. (Ctrl+Shift+W on a live session asks
# "Close this tab?" first, and that question would take the keys meant for the next quick connect.)
$XI type "exit"; key Return 1.2
# The same address without Private is recorded (and so listed under Recent in the sidebar).
key ctrl+shift+n 1.0
$XI type "$PRIV_TEXT"; key Return 2.5
shot 21e-recent-connections-listed
check "3: the same address, not private, is in the quick-connect history" '[ "$(dbq "SELECT count(*) FROM history_quick_connect WHERE text='"'"'$PRIV_TEXT'"'"'")" = 1 ]'
# Not private, so the host key question is a normal one: trust it, log in, and leave the same way.
key y 2.5
L1=$(sshd_logins)
$XI type "$PASSWORD"; key Return 0.5; until_ok '[ "$(sshd_logins)" -gt "$L1" ]' 10; sleep 1.0
$XI type "exit"; key Return 1.2

# --- 4. saved passwords: unlock, reveal, change master password, delete
key ctrl+shift+p 0.8; $XI type "saved pass"; sleep 0.4; key Return 1.5
key Tab 0.3; key Return 1.2
$XI type "$MASTER"; key Return 1.8
shot 22-manager-unlocked
click 708 207 0.8
shot 23-reveal-asks-for-the-master-password
$XI type "wrong master pw"; key Return 1.5
shot 24-reveal-wrong-password
$XI type "$MASTER"; key Return 1.5
shot 25-revealed-bullets
click 500 375 0.6
shot 26-revealed-shown
click 357 132 0.8
shot 27-change-master-password-panel
$XI type "$MASTER"; key Tab 0.2; $XI type "$NEWMASTER"; key Tab 0.2; $XI type "$NEWMASTER"; sleep 0.4
shot 28-change-master-typed-strength
key Return 2.5
shot 29-master-changed
click 781 207 0.8
shot 30-delete-saved-password-confirm
key Tab 0.3; key Return 1.2
shot 31-saved-password-deleted
key Escape 0.8
check "the manager flows left the app running" alive
stop_app

# --- 5. a startup port forward that cannot bind is reported inside the tab
start_app
key ctrl+shift+f 0.5; $XI type "Forward"; sleep 0.6; key Down 0.4; key Return 1.5
shot 32-forward-bookmark-unlock
$XI type "$NEWMASTER"; key Return 0.4; until_ok '[ "$(connections)" -ge 1 ]' 12; sleep 1.4
shot 33-forward-host-key
key y 2.5
shot 34-failed-forward-notice
stop_app

# --- 6. auto-lock: one lock after one idle minute, one toast, no repeat
NEKOTERM_SEED_JSON='{"ui.auto_lock_minutes":1}' NEKOTERM_DATA_DIR="$DATA" cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >/dev/null 2>&1
start_app
key ctrl+shift+p 0.8; $XI type "saved pass"; sleep 0.4; key Return 1.5
key Tab 0.3; key Return 1.2
$XI type "$NEWMASTER"; key Return 3.0
shot 35-unlocked-before-the-idle-minute
key Escape 0.8
sleep 57
shot 36-just-before-the-lock
sleep 4
shot 37-locked-after-idle-toast
sleep 75
shot 38-no-second-toast
key ctrl+shift+f 0.5; $XI type "Bravo"; sleep 0.6; key Down 0.4; key Return 2.0
shot 38b-connect-asks-for-the-master-password-because-it-locked
key Escape 0.8
check "auto-lock left the app running" alive
stop_app

# --- 6b. the first tab uses the stored default_shell (the tab is created after the store opens)
cat > "$OUT/marker-shell.sh" <<SH
#!/bin/bash
touch "$OUT/marker-shell-ran"
exec /bin/bash
SH
chmod +x "$OUT/marker-shell.sh"
rm -f "$OUT/marker-shell-ran"
NEKOTERM_SEED_JSON="{\"default_shell\":\"$OUT/marker-shell.sh\",\"ui.auto_lock_minutes\":0}" NEKOTERM_DATA_DIR="$DATA" cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >/dev/null 2>&1
start_app
shot 38c-first-tab-with-stored-default-shell
for _ in $(seq 25); do [ -e "$OUT/marker-shell-ran" ] && break; sleep 0.2; done
check "first tab started the stored default_shell" '[ -e "$OUT/marker-shell-ran" ]'
stop_app

# --- 8. a bookmark whose host is an ssh_config alias: the editor says what the config contributes (and does not insist
# on a user name the config supplies), and connecting uses it (HostName, Port, User) with the saved password.
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
cat > "$OUT/ssh_config" <<CFG
Host alias-box
  HostName 127.0.0.1
  Port $PORT_MODERN
  User tester
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
rm -rf "$DATA"; rm -f "$OUT/known_hosts"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" NEKOTERM_SEED_ALIAS=alias-box \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
P0=$(accepted)
start_app
key ctrl+shift+f 0.5; $XI type "Aliased"; sleep 0.8; key Down 0.4
key shift+F10 0.8; key Down 0.3; key Down 0.3; key Return 1.8
shot 43-editor-of-an-alias-bookmark-from-ssh-config
key Escape 1.2
key Return 1.5
$XI type "$MASTER"; key Return 0.4; until_ok '[ "$(connections)" -ge 1 ]' 12; sleep 1.4
shot 44-alias-bookmark-host-key-prompt
key y 0.5; until_ok '[ "$(accepted)" -gt "$P0" ]' 12; sleep 1.0
shot 45-alias-bookmark-connected
check "8: the alias bookmark logged in (HostName, Port and User came from ssh_config; the saved password was used)" '[ "$(accepted)" -gt "$P0" ]'
stop_app

# --- 9. one running instance per profile: a second launch hands over and exits instead of opening the same database and
# vault; one that cannot be handed to is refused with a message (never opened).
windows() { xwininfo -root -tree | grep -cE '1000x640'; }
rm -rf "$DATA"; rm -f "$OUT/known_hosts"
start_app
WIN1=$(windows)
"$BIN" >"$OUT/second.log" 2>&1; S1=$?
check "9: a second launch for the same profile exited with status 0" '[ $S1 -eq 0 ]'
check "9: and said it handed over" 'grep -q "already running for this profile" "$OUT/second.log"'
sleep 1.0
check "9: and opened no second window" '[ "$(windows)" = "$WIN1" ]'
shot 46-after-a-second-launch-one-window
"$BIN" ssh "tester@127.0.0.1:$PORT_MODERN" >"$OUT/second2.log" 2>&1; S2=$?
until_ok '[ "$(connections)" -ge 1 ]' 10
check "9: a second launch with an ssh target exited with status 0" '[ $S2 -eq 0 ]'
check "9: the running instance opened that tab (it holds the server connection)" '[ "$(connections)" -ge 1 ]'
shot 47-the-handed-over-ssh-tab-in-the-running-window
stop_app
# An instance that holds the profile's lock but listens nowhere: the launch waits a few seconds, then refuses.
python3 -c "
import fcntl, sys, time
f = open(sys.argv[1], 'a'); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(9)" "$DATA/nekoterm.lock" & HOLD=$!
sleep 0.5
T0=$SECONDS
"$BIN" >"$OUT/third.log" 2>&1; S3=$?
check "9: a profile held by an instance that cannot be reached is refused with status 1" '[ $S3 -eq 1 ]'
check "9: with a message that says nothing was opened" 'grep -q "Nothing was opened" "$OUT/third.log"'
check "9: after waiting for it to come up" '[ $((SECONDS - T0)) -ge 3 ]'
kill $HOLD 2>/dev/null; wait $HOLD 2>/dev/null

# --- 7. a temporary profile after the data file could not be opened
: > "$OUT/notadir"
NEKOTERM_DATA_DIR="$OUT/notadir/sub" start_app
shot 39-store-could-not-open
click 352 434 1.5
shot 40-temporary-profile-banner
key ctrl+comma 1.0; click 159 327; shot 41-temporary-secrets-settings
click 614 189 0.8; shot 42-backend-cannot-change
key Escape 0.8
stop_app

echo "paths e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
