#!/bin/bash
# A locked system keyring that shows its own unlock dialog, headless (Xvfb + lavapipe), with a
# THROWAWAY data directory, a PRIVATE session bus and the fake secret service in "unlock-delay"
# mode (it answers every liveness question at once, starts locked, and blocks the unlock for 8 s,
# as a real keyring does while the user types the login password). The real keyring is never touched.
# Needs dbus-daemon, python3 with dbus and gi, openssl, Xvfb. No SSH fixture.
#
#   scripts/e2e-keychain-wait.sh [output-dir]      (default: target/e2e-keychain-wait)
#
#   A. the first save resolves the secret backend (Automatic): after a second the window shows
#      "Waiting for the system keychain. If it shows an unlock dialog, unlock it there." with Cancel;
#      when the fake unlock completes the save succeeds, the keychain is chosen and nothing says the
#      keychain is broken.
#   B. the keyring locks again; a second save waits the same way; Cancel ends the wait, the editor
#      says so, the bookmark is kept without its password and the keychain is not marked broken.
#      (The first call the save makes is a read, so that is what is abandoned; a write abandoned
#      while it waits, which is taken back with a notice when it lands, is covered by
#      nekoterm-store/tests/keychain_unlock.rs.)
#   C. as B over the editor: Esc does not end the wait (plain Esc never does: a dialog owns it here,
#      and over a terminal it belongs to the program in it); the bar says to press Cancel or use
#      the command palette, and Cancel ends it.
# The shots must be looked at by eye.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-keychain-wait}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
for t in dbus-daemon python3 openssl Xvfb; do command -v "$t" >/dev/null || { echo "missing: $t"; exit 1; }; done
DATA="$OUT/data"
export NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" SHELL=/bin/bash
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
PASSWORD="kc-wait-pw-1"

# Private bus and the fake secret service on it. The bus has NO service directories at all
# (tests/support/private-bus.conf), and the bus and the fake service get a private runtime
# directory, home and data directory: if the fake service is missing, slow or dead, nothing can be
# activated, so a real keyring daemon is never started against the developer's keyring files.
# (a short path under /tmp: a socket path is limited to about 100 characters)
PRIV=$(mktemp -d /tmp/nekoterm-kcw.XXXXXX); mkdir -p "$PRIV/run" "$PRIV/home" "$PRIV/data"; chmod 700 "$PRIV/run"
trap 'kill ${BUS:-0} ${FAKE:-0} 2>/dev/null; rm -rf "$PRIV"' EXIT
PRIVENV=(XDG_RUNTIME_DIR="$PRIV/run" HOME="$PRIV/home" XDG_DATA_HOME="$PRIV/data")
env -u DBUS_SESSION_BUS_ADDRESS "${PRIVENV[@]}" dbus-daemon --config-file="$ROOT/crates/nekoterm-store/tests/support/private-bus.conf" --nofork --print-address=3 3>"$OUT/bus.addr" >/dev/null 2>&1 & BUS=$!
for _ in $(seq 50); do [ -s "$OUT/bus.addr" ] && break; sleep 0.1; done
export DBUS_SESSION_BUS_ADDRESS=$(head -1 "$OUT/bus.addr")
[ -n "$DBUS_SESSION_BUS_ADDRESS" ] || { echo "the private bus did not start"; kill $BUS; exit 1; }
if busctl --address="$DBUS_SESSION_BUS_ADDRESS" --activatable list 2>/dev/null | grep -q 'org.freedesktop.secrets'; then
  echo "the private bus can activate a secret service; refusing to continue"; kill $BUS; exit 1
fi
env "${PRIVENV[@]}" python3 "$ROOT/crates/nekoterm-store/tests/support/fake_secret_service.py" unlock-delay 8 >"$OUT/fake.log" 2>&1 & FAKE=$!
for _ in $(seq 50); do grep -q ready "$OUT/fake.log" && break; sleep 0.1; done
grep -q ready "$OUT/fake.log" || { echo "the fake secret service did not start (python3-dbus, python3-gi?)"; kill $BUS $FAKE; exit 1; }

N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} $XVFB $FAKE $BUS 2>/dev/null; rm -rf "$PRIV"' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
shot() { xwd -id "$W" -out "$OUT/$1.xwd" && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
key() { $XI key "$1"; sleep "${2:-0.25}"; }
dbc() { python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute(sys.argv[2]).fetchone()[0])' "$DATA/nekoterm.db" "$1"; }
tab() { for _ in $(seq "$1"); do $XI key Tab; sleep 0.12; done; }
. "$ROOT/scripts/lib-editor.sh"
. "$ROOT/scripts/lib-xvfb.sh"
ensure_xvfb || exit 1
"$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
sleep 2.5
$XI move $((WX+600)) $((WY+300))

# A bookmark with a typed password, saved with Ctrl+Enter.
new_bookmark() {
  key ctrl+shift+o 1.2
  $XI type "$1"; sleep 0.4
  editor_tab_to_host   # to Host (Title, the Type group, Host)
  $XI type "127.0.0.1"; sleep 0.2; key Tab 0.2; $XI key ctrl+a; $XI type "22"; sleep 0.2; key Tab 0.2
  $XI type "tester"; sleep 0.4
  editor_type_password "$PASSWORD"
}

# --- A: the unlock takes 8 s; the save waits for it and succeeds
new_bookmark "First"
shot a01-editor-filled
key ctrl+Return 3.0
shot a02-waiting-for-the-keychain
check "A: the app is still running" 'kill -0 $APP'
sleep 9
shot a03-saved-after-the-unlock
check "A: the keychain was chosen (not the vault)" '[ "$(dbc "SELECT value FROM settings WHERE key = '"'"'secret_backend_resolved'"'"'")" = "\"keychain\"" ]'
check "A: the password has a binding row, so it will be used" '[ "$(dbc "SELECT count(*) FROM secret_bindings")" -ge 1 ]'
check "A: the Tab walk put the typed host and user into the right fields" "[ \"\$(dbc \"SELECT host || '|' || username FROM bookmarks WHERE title = 'First'\")\" = '127.0.0.1|tester' ]"
check "A: no password in the log or the database" '! grep -aq "$PASSWORD" "$OUT/app.log" && ! grep -aq "$PASSWORD" "$DATA/nekoterm.db"'

# --- B: locked again; cancel the wait
BEFORE=$(dbc "SELECT count(*) FROM secret_bindings")
kill -USR1 $FAKE; sleep 0.5
new_bookmark "Second"
key ctrl+Return 2.5
shot b04-waiting-again
CX=${CANCEL_X:-$((WX+725))}; CY=${CANCEL_Y:-$((WY+62))}
$XI click "$CX" "$CY"; sleep 1.2
shot b05-cancelled
check "B: the app is still running" 'kill -0 $APP'
check "B: cancelling stored no password" '[ "$(dbc "SELECT count(*) FROM secret_bindings")" = "$BEFORE" ]'
sleep 9
shot b06-after-the-abandoned-call-finished
check "B: the keychain was not marked broken (no 'did not answer' in the window log)" '! grep -aq "did not answer" "$OUT/app.log"'

# --- C: locked again; Esc does not cancel (plain Esc is never taken for the wait); the Cancel
# button does, and so does the palette action ("Cancel waiting for the system keychain")
BEFORE=$(dbc "SELECT count(*) FROM secret_bindings")
kill -USR1 $FAKE; sleep 0.5
new_bookmark "Third"
key ctrl+Return 2.5
shot c07-waiting-cancel-hint
key Escape 1.0
shot c08-esc-did-not-cancel
check "C: Esc did not end the wait (the bar is still there; look at c08) and the app runs" 'kill -0 $APP'
$XI click "$CX" "$CY"; sleep 1.2
shot c09-cancelled
check "C: cancelling stored no password" '[ "$(dbc "SELECT count(*) FROM secret_bindings")" = "$BEFORE" ]'
sleep 9
check "C: the keychain was not marked broken" '! grep -aq "did not answer" "$OUT/app.log"'
kill $APP 2>/dev/null; wait $APP 2>/dev/null
echo "shots in $OUT"
exit $FAIL
